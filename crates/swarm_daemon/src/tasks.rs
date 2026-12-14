//! Starting a task or a worker: the work in `swarm_core`, then the setup script as a
//! terminal, then the agent.

use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use swarm_core::prompts::{self, PromptFile};
use swarm_core::store::NewMessage;
use swarm_core::{PreparedTask, PreparedWorker};
use swarm_protocol::{
    AgentId, AgentInfo, AgentKind, AgentRole, CloseCheck, CloseFailure, CloseStep, CreateTask,
    CreateTerminal, Event, MessageKind, PlanDraft, ProjectId, RemoveCheck, TaskCloseCheck, TaskId,
    TaskInfo, TerminalId, TerminalKind,
};
use swarm_term::TerminalInput;
use swarm_term::{ExitStatus, Palette, Rgb, Size};

use crate::Services;
use crate::agents::{
    AfterFirstMessage, Agents, CommandNotFound, Place, Start, grill_key, lock, start_key,
};
use crate::hub::Extras;
use crate::messages::check_plan_size;

/// Default size and colors of a setup or agent terminal; the app resizes it when it
/// attaches.
pub(crate) const TERMINAL_SIZE: Size = Size {
    cols: 100,
    rows: 30,
    cell_width: 8,
    cell_height: 16,
};

pub(crate) const TERMINAL_PALETTE: Palette = Palette {
    fg: Rgb(230, 230, 230),
    bg: Rgb(10, 10, 12),
    cursor: Rgb(255, 255, 255),
    ansi: [
        Rgb(0, 0, 0),
        Rgb(205, 49, 49),
        Rgb(13, 188, 121),
        Rgb(229, 229, 16),
        Rgb(36, 114, 200),
        Rgb(188, 63, 188),
        Rgb(17, 168, 205),
        Rgb(229, 229, 229),
        Rgb(102, 102, 102),
        Rgb(241, 76, 76),
        Rgb(35, 209, 139),
        Rgb(245, 245, 67),
        Rgb(59, 142, 234),
        Rgb(214, 112, 214),
        Rgb(41, 184, 219),
        Rgb(255, 255, 255),
    ],
};

/// How long the processes of a closing task get to end on SIGTERM before SIGKILL.
const CLOSE_GRACE: Duration = Duration::from_secs(5);

/// How long a close waits for processes after SIGKILL.
const CLOSE_KILL_WAIT: Duration = Duration::from_secs(5);

const CLOSE_POLL: Duration = Duration::from_millis(25);

/// The name of a Start orchestrator.
const START_NAME: &str = "start";

/// The name of a grill agent.
const GRILL_NAME: &str = "grill";

/// How the setup script went, as the orchestrator needs to know it.
enum Setup {
    None,
    /// The script could not even start.
    Failed,
    Running(flume::Receiver<Option<ExitStatus>>),
}

/// Makes the task and starts its setup script without waiting for it. `reply` gets
/// the task first; the orchestrator starts after it, once the setup has ended.
/// `created_by` is the Start orchestrator that asked for the task, if one did.
pub(crate) fn create(
    services: &Services,
    request: &CreateTask,
    created_by: Option<AgentId>,
    reply: impl FnOnce(&TaskInfo),
) -> Result<()> {
    if services.agents.is_removing(request.project) {
        bail!("the project is being removed");
    }

    let plan = request
        .orchestrator
        .map(|kind| services.agents.plan(kind, AgentRole::Orchestrator))
        .transpose()?;

    let PreparedTask {
        mut task,
        setup,
        env,
        switched_project_folder,
    } = services
        .projects
        .create_task_by(request, created_by, &services.agents.branch_prefix())?;

    // A removal that began while the task was made did not see it.
    if services.agents.is_removing(task.project) {
        services
            .projects
            .discard_task(&task, switched_project_folder);

        bail!("the project is being removed");
    }

    let agent = match plan {
        Some(plan) => {
            match services
                .agents
                .register_asked_by(created_by, &Place::of_task(&task), plan)
            {
                Ok(info) => {
                    task.agents.push(info.clone());

                    Some(info.id)
                }
                Err(error) => {
                    services
                        .projects
                        .discard_task(&task, switched_project_folder);

                    return Err(error.context("cannot record the orchestrator"));
                }
            }
        }
        None => None,
    };

    if let (Some(orchestrator), None, Some(text)) =
        (agent, created_by, request.first_message.as_deref())
    {
        record_brief(services, &task, orchestrator, text);
    }

    let setup = match setup {
        None => Setup::None,
        Some(script) => match start_setup(
            services,
            &SetupSite {
                task: task.id,
                cwd: &task.worktree,
                record: true,
            },
            script,
            env.clone(),
        ) {
            Ok((terminal, done)) => {
                task.setup_terminal = Some(terminal);

                Setup::Running(done)
            }
            Err(error) => {
                log::error!("cannot start the setup of task {}: {error:#}", task.id.0);

                Setup::Failed
            }
        },
    };

    reply(&task);

    if let Some(agent) = agent {
        let start = Start {
            agent,
            task_name: task.name.clone(),
            env,
            first_message: request.first_message.clone(),
            after_first_message: None,
        };
        start_agent(services, start, setup);
    }

    Ok(())
}

/// What closing the task would throw away, with the user's terminals the daemon hosts.
pub(crate) fn close_check(services: &Services, id: TaskId) -> Result<CloseCheck> {
    let mut check = services.projects.close_check(id)?;

    let key = id.terminal_key();
    let user_terminals = services
        .terminals
        .list()
        .into_iter()
        .filter(|info| info.task.as_deref() == Some(key.as_str()))
        .filter(|info| info.kind == TerminalKind::User && info.exit.is_none())
        .count();
    check.user_terminals = u32::try_from(user_terminals).unwrap_or(u32::MAX);

    Ok(check)
}

/// Closes a task: stops its agents and all its terminals, then removes its worktrees
/// and tells every client. Nothing new starts in the task from the first step on.
/// `confirmed` is the check the user saw; closing refuses when it would lose more.
pub(crate) fn close(services: &Services, id: TaskId, confirmed: &CloseCheck) -> Result<()> {
    close_with_branch(services, id, confirmed, None)
}

/// Like [`close`], and deletes `merged_branch` too, before the clients learn that the
/// task closed. Every client hears each step, and a failure.
pub(crate) fn close_with_branch(
    services: &Services,
    id: TaskId,
    confirmed: &CloseCheck,
    merged_branch: Option<&str>,
) -> Result<()> {
    services.projects.task(id)?;
    if !services.agents.begin_close(id) {
        bail!("task {} is closing already", id.0);
    }
    report_step(services, id, CloseStep::StoppingAgents);

    let result = stop_and_close(services, id, confirmed, merged_branch);
    if let Err(error) = &result {
        services.agents.abort_close(id);
        let reason = match error.downcast_ref::<CloseFailure>() {
            Some(CloseFailure::WouldLoseMore) => CloseFailure::WouldLoseMore,
            _ => CloseFailure::Other(format!("{error:#}")),
        };

        services
            .clients
            .broadcast(&Event::CloseFailed { task: id, reason });
    }

    result
}

fn report_step(services: &Services, id: TaskId, step: CloseStep) {
    services
        .clients
        .broadcast(&Event::CloseProgress { task: id, step });
}

/// Closes a task the user asked to close, alone or with its project. The close is refused
/// while a push or merge of the task's pull request runs: it keeps the worktree in use.
pub(crate) fn close_asked(services: &Services, id: TaskId, confirmed: &CloseCheck) -> Result<()> {
    services
        .pull_requests
        .begin(id)
        .and_then(|_busy| close(services, id, confirmed))
}

/// True when closing would lose something `confirmed` did not show. Running agents and
/// terminals are left out: they were stopped since.
fn loses_more(confirmed: &CloseCheck, now: &CloseCheck) -> bool {
    now.uncommitted_files > confirmed.uncommitted_files
        || now
            .unmerged_workers
            .iter()
            .any(|name| !confirmed.unmerged_workers.contains(name))
}

fn stop_and_close(
    services: &Services,
    id: TaskId,
    confirmed: &CloseCheck,
    merged_branch: Option<&str>,
) -> Result<()> {
    if !stop_processes(services, Scope::Task(id)) {
        bail!("some processes of the task did not end; try again");
    }

    let now = close_check(services, id)?;
    if loses_more(confirmed, &now) {
        bail!(CloseFailure::WouldLoseMore);
    }

    let mut deleting = false;
    let closed = services.projects.close_task_reporting(id, &mut |step| {
        deleting |= step == CloseStep::DeletingBranch;
        report_step(services, id, step);
    })?;

    if let Some(branch) = merged_branch {
        if !deleting {
            report_step(services, id, CloseStep::DeletingBranch);
        }
        if let Err(error) = services.projects.delete_merged_branch(&closed.task, branch) {
            log::warn!("cannot delete the merged branch {branch}: {error}");
        }
    }

    for agent in closed.stopped {
        services.clients.broadcast(&Event::AgentChanged { agent });
    }
    services
        .clients
        .broadcast(&Event::TaskChanged { task: closed.task });
    services.checks.forget(id);
    services.pull_requests.forget(id);

    Ok(())
}

/// Who a stop reaches: the agents and terminals of a task, the Start orchestrator, the
/// grill agent and the terminals of a project's Start tab, or only the grill agent.
#[derive(Debug, Clone, Copy)]
enum Scope {
    Task(TaskId),
    Start(ProjectId),
    Grill(ProjectId),
}

impl Scope {
    /// The `task` keys of the terminals in this scope.
    fn keys(self) -> Vec<String> {
        match self {
            Self::Task(task) => vec![task.terminal_key()],
            Self::Start(project) => vec![start_key(project), grill_key(project)],
            Self::Grill(project) => vec![grill_key(project)],
        }
    }

    /// Marks the live agents as stopped on purpose. Returns the terminals of those that run.
    fn stop_agents(self, agents: &Agents) -> Vec<TerminalId> {
        match self {
            Self::Task(task) => agents.stop_task_agents(task),
            Self::Start(project) => {
                let mut terminals = agents.stop_start_agents(project);
                terminals.extend(agents.stop_grill_agents(project));

                terminals
            }
            Self::Grill(project) => agents.stop_grill_agents(project),
        }
    }

    fn has_live(self, agents: &Agents) -> bool {
        match self {
            Self::Task(task) => agents.has_live(task),
            Self::Start(project) => agents.has_live_start_or_grill(project),
            Self::Grill(project) => agents.has_live_grill(project),
        }
    }
}

/// Ends every agent and process terminal of the scope: SIGTERM, then SIGKILL after
/// [`CLOSE_GRACE`]. Repeats while new ones show up from a request that was under way.
/// False when something of the scope is still alive at the end.
fn stop_processes(services: &Services, scope: Scope) -> bool {
    let keys = scope.keys();

    for _ in 0..3 {
        let mut running = scope.stop_agents(&services.agents);
        running.extend(
            services
                .terminals
                .list()
                .into_iter()
                .filter(|info| info.task.as_ref().is_some_and(|key| keys.contains(key)))
                .map(|info| info.id),
        );
        running.sort_unstable();
        running.dedup();

        if running.is_empty() && !scope.has_live(&services.agents) {
            return true;
        }

        for terminal in &running {
            let Some(hub) = services.terminals.get(*terminal) else {
                continue;
            };
            if !hub.signal(libc::SIGTERM) {
                hub.send_input(TerminalInput::Kill);
            }
        }
        if wait_until_ended(services, scope, &running, CLOSE_GRACE) {
            continue;
        }

        for terminal in &running {
            let Some(hub) = services.terminals.get(*terminal) else {
                continue;
            };
            if !hub.signal(libc::SIGKILL) {
                hub.send_input(TerminalInput::Kill);
            }
        }
        if !wait_until_ended(services, scope, &running, CLOSE_KILL_WAIT) {
            log::warn!("{scope:?} still has processes after SIGKILL");

            return false;
        }
    }

    !scope.has_live(&services.agents) && !has_terminals(services, &keys)
}

fn has_terminals(services: &Services, keys: &[String]) -> bool {
    services
        .terminals
        .list()
        .iter()
        .any(|info| info.task.as_ref().is_some_and(|key| keys.contains(key)))
}

/// True when the terminals are gone and their agents have ended, within `timeout`.
fn wait_until_ended(
    services: &Services,
    scope: Scope,
    terminals: &[TerminalId],
    timeout: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;

    loop {
        let gone = terminals
            .iter()
            .all(|terminal| services.terminals.get(*terminal).is_none());
        if gone && !scope.has_live(&services.agents) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }

        thread::park_timeout(CLOSE_POLL);
    }
}

/// What removing the project would throw away: the close check of each open task.
pub(crate) fn remove_check(services: &Services, project: ProjectId) -> Result<RemoveCheck> {
    let tasks = services
        .projects
        .open_tasks(project)?
        .into_iter()
        .map(|task| {
            Ok(TaskCloseCheck {
                check: close_check(services, task.id)?,
                task: task.id,
                name: task.name,
            })
        })
        .collect::<Result<_>>()?;

    Ok(RemoveCheck { tasks })
}

/// Removes a project: closes every open task as [`close`] does, stops the Start
/// orchestrator and the terminals of its Start tab, then removes its rows. The files in
/// the project root stay. `confirmed` is the check the user saw. Nothing is closed when
/// a task is open that it does not list, or when a task would lose more than it showed.
/// A task that cannot close stops the removal; the tasks closed before it stay closed.
pub(crate) fn remove_project(
    services: &Services,
    project: ProjectId,
    confirmed: &RemoveCheck,
) -> Result<()> {
    let Some(_removing) = services.agents.begin_remove(project) else {
        bail!("project {} is being removed already", project.0);
    };

    // What began before the guard is recorded now, so the list below holds it.
    services.projects.wait_for_creations();

    let open = services.projects.open_tasks(project)?;
    let mut to_close = Vec::new();
    for task in &open {
        let Some(shown) = confirmed.tasks.iter().find(|shown| shown.task == task.id) else {
            bail!("a task opened since; check again");
        };
        if loses_more(&shown.check, &close_check(services, task.id)?) {
            bail!(CloseFailure::WouldLoseMore);
        }

        to_close.push((task, &shown.check));
    }

    for (task, check) in to_close {
        close_asked(services, task.id, check)
            .with_context(|| format!("cannot close {}", task.name))?;
    }

    if !stop_processes(services, Scope::Start(project)) {
        bail!("some terminals of the project did not end; try again");
    }

    services.projects.remove(project)?;
    services.processes.forget_project(project);

    Ok(())
}

/// Starts the project's Start orchestrator in the project root, or returns the one that
/// runs. It has no setup script. With a `plan` that is its first message and its brief;
/// the project's plan draft goes once the plan was typed in, so a start that fails keeps
/// it. Without a `plan` the user speaks first. A `plan` is refused while a Start
/// orchestrator runs.
pub(crate) fn start_orchestrator(
    services: &Services,
    project: ProjectId,
    kind: Option<AgentKind>,
    plan: Option<String>,
) -> Result<AgentInfo> {
    if let Some(plan) = &plan {
        if plan.trim().is_empty() {
            bail!("a plan needs text");
        }
        check_plan_size(plan)?;
    }
    if lock(&services.store)
        .project_agent(project, AgentRole::Grill)?
        .is_some()
    {
        bail!("a grill agent runs: wait for it to end or stop it");
    }

    let kind = kind.unwrap_or_else(|| services.agents.default_kind());
    let launch = services.agents.plan(kind, AgentRole::StartOrchestrator)?;

    let (agent, created) =
        services
            .projects
            .start_agent_or(project, AgentRole::StartOrchestrator, |root, base| {
                services
                    .agents
                    .register(
                        &Place {
                            project,
                            task: None,
                            name: START_NAME,
                            worktree: root,
                            branch: base,
                            ports: &[],
                        },
                        launch,
                    )
                    .map_err(|error| swarm_core::Error::Invalid(format!("{error:#}")))
            })?;
    if !created {
        if plan.is_some() {
            bail!("the Start orchestrator already runs");
        }

        return Ok(services.agents.info(agent.id).unwrap_or(agent));
    }

    services.agents.announce(agent.id);
    let mut after_first_message = None;
    if let Some(plan) = &plan {
        record_plan(services, project, agent.id, plan);
        after_first_message = Some(clear_plan_draft_later(services, project));
    }

    let start = Start {
        agent: agent.id,
        task_name: String::new(),
        env: Vec::new(),
        first_message: plan,
        after_first_message,
    };
    start_agent(services, start, Setup::None);

    Ok(services.agents.info(agent.id).unwrap_or(agent))
}

/// Starts the project's grill agent in the project root with the idea as its first
/// message. The idea is also the plan draft, so it stays even if the agent never writes.
/// It is refused while the Start orchestrator or a grill agent runs.
pub(crate) fn start_grill(
    services: &Services,
    project: ProjectId,
    kind: Option<AgentKind>,
    idea: String,
) -> Result<AgentInfo> {
    if idea.trim().is_empty() {
        bail!("an idea needs text");
    }
    check_plan_size(&idea)?;
    if lock(&services.store)
        .project_agent(project, AgentRole::StartOrchestrator)?
        .is_some()
    {
        bail!("the Start orchestrator already runs");
    }

    let kind = kind.unwrap_or_else(|| services.agents.default_kind());
    let launch = services.agents.plan(kind, AgentRole::Grill)?;

    let (agent, created) =
        services
            .projects
            .start_agent_or(project, AgentRole::Grill, |root, base| {
                services.projects.set_plan_draft(project, Some(&idea))?;

                services
                    .agents
                    .register(
                        &Place {
                            project,
                            task: None,
                            name: GRILL_NAME,
                            worktree: root,
                            branch: base,
                            ports: &[],
                        },
                        launch,
                    )
                    .map_err(|error| swarm_core::Error::Invalid(format!("{error:#}")))
            })?;
    if !created {
        bail!("a grill agent already runs");
    }

    services.agents.announce(agent.id);
    let start = Start {
        agent: agent.id,
        task_name: String::new(),
        env: Vec::new(),
        first_message: Some(idea),
        after_first_message: None,
    };
    start_agent(services, start, Setup::None);

    Ok(services.agents.info(agent.id).unwrap_or(agent))
}

/// Asks the grill agent to write the plan now and end.
pub(crate) fn finish_grill(services: &Services, project: ProjectId) -> Result<()> {
    let grill = running_grill(services, project)?;

    services.messages.post(&NewMessage {
        project,
        task: None,
        from: None,
        to: grill.id,
        kind: MessageKind::WritePlan,
        text: "Write the plan now with what you know: run `swarm plan write -` with the plan on stdin, then run `swarm exit`.",
        delivered: false,
    })?;
    services.agents.deliver_unread(grill.id);

    Ok(())
}

/// Stops the grill agent for good, as the user's choice. The plan draft stays.
pub(crate) fn stop_grill(services: &Services, project: ProjectId) -> Result<()> {
    running_grill(services, project)?;

    if !stop_processes(services, Scope::Grill(project)) {
        bail!("the grill agent did not end; try again");
    }

    Ok(())
}

fn running_grill(services: &Services, project: ProjectId) -> Result<AgentInfo> {
    lock(&services.store)
        .project_agent(project, AgentRole::Grill)?
        .ok_or_else(|| anyhow!("no grill agent runs"))
}

/// Keeps the plan as the brief of the Start orchestrator. A failure is logged: the agent
/// gets the plan anyway. The plan draft stays until the plan was typed in, see
/// [`clear_plan_draft_later`].
fn record_plan(services: &Services, project: ProjectId, agent: AgentId, plan: &str) {
    let posted = services.messages.post(&NewMessage {
        project,
        task: None,
        from: None,
        to: agent,
        kind: MessageKind::Brief,
        text: plan,
        delivered: true,
    });
    if let Err(error) = posted {
        log::error!("cannot store the plan of project {}: {error:#}", project.0);
    }
}

/// Keeps the first message as the brief of a task's orchestrator, for a task the user
/// made. A failure is logged: the agent gets the message anyway.
fn record_brief(services: &Services, task: &TaskInfo, agent: AgentId, text: &str) {
    let posted = services.messages.post(&NewMessage {
        project: task.project,
        task: Some(task.id),
        from: None,
        to: agent,
        kind: MessageKind::Brief,
        text,
        delivered: true,
    });
    if let Err(error) = posted {
        log::error!("cannot store the brief of task {}: {error:#}", task.id.0);
    }
}

/// Clears the project's plan draft once the plan was pasted and Enter was sent. A failure
/// is logged.
fn clear_plan_draft_later(services: &Services, project: ProjectId) -> AfterFirstMessage {
    let projects = Arc::clone(&services.projects);

    Box::new(move || {
        if let Err(error) = projects.set_plan_draft(project, None) {
            log::error!(
                "cannot clear the plan draft of project {}: {error:#}",
                project.0
            );
        }
    })
}

/// The project's saved plan draft with the plan template of its prompt layers.
pub(crate) fn plan_draft(services: &Services, project: ProjectId) -> Result<PlanDraft> {
    let root = services.projects.project_path(project)?;
    let text = services.projects.plan_draft(project)?;
    let template = prompts::layered(PromptFile::Plan, services.config_dir.as_deref(), &root);

    Ok(PlanDraft { text, template })
}

/// Keeps the plan draft of the project. Text that is only whitespace clears it.
pub(crate) fn save_plan_draft(
    services: &Services,
    project: ProjectId,
    text: Option<&str>,
) -> Result<()> {
    if let Some(text) = text {
        check_plan_size(text)?;
    }

    let text = text.filter(|text| !text.trim().is_empty());
    services.projects.set_plan_draft(project, text)?;

    Ok(())
}

/// Runs the worker's setup script without waiting, then starts the worker with `brief`
/// as its first message. The caller has the worker already; a failure shows as its status.
pub(crate) fn start_worker(
    services: &Services,
    prepared: PreparedWorker,
    task: &TaskInfo,
    brief: String,
) {
    let agent = prepared.agent.id;

    let setup = match prepared.setup {
        None => Setup::None,
        Some(script) => match start_setup(
            services,
            &SetupSite {
                task: task.id,
                cwd: &prepared.agent.worktree,
                record: false,
            },
            script,
            prepared.env.clone(),
        ) {
            Ok((_, done)) => Setup::Running(done),
            Err(error) => {
                log::error!("cannot start the setup of worker {}: {error:#}", agent.0);

                Setup::Failed
            }
        },
    };

    let start = Start {
        agent,
        task_name: task.name.clone(),
        env: prepared.env,
        first_message: Some(brief),
        after_first_message: None,
    };
    start_agent(services, start, setup);
}

/// Waits for the setup on its own thread, then starts the agent or marks it failed.
fn start_agent(services: &Services, start: Start, setup: Setup) {
    let agents = Arc::clone(&services.agents);
    let agent = start.agent;

    let spawned = thread::Builder::new()
        .name(format!("start-agent-{}", agent.0))
        .spawn(move || {
            let setup_worked = match setup {
                Setup::None => true,
                Setup::Failed => false,
                Setup::Running(done) => {
                    matches!(done.recv(), Ok(Some(ExitStatus::Code(0))))
                }
            };
            if !setup_worked {
                agents.fail(agent, "Setup failed");

                return;
            }

            if let Err(error) = agents.start(start) {
                log::error!("cannot start agent {}: {error:#}", agent.0);
                agents.fail(agent, start_failure(&error));
            }
        });

    if let Err(error) = spawned {
        log::error!("cannot start a thread for agent {}: {error}", agent.0);
        services.agents.fail(agent, "Cannot start the agent");
    }
}

/// The short text the status shows; the full error goes to the log.
fn start_failure(error: &anyhow::Error) -> &'static str {
    if error.downcast_ref::<CommandNotFound>().is_some() {
        "Command not found"
    } else {
        "Cannot start"
    }
}

/// Where a setup script runs and whether the task row keeps its terminal and exit.
struct SetupSite<'a> {
    task: TaskId,
    cwd: &'a Path,
    /// True for a task's own setup; a worker's setup leaves the task row alone.
    record: bool,
}

fn start_setup(
    services: &Services,
    site: &SetupSite<'_>,
    script: String,
    env: Vec<(String, String)>,
) -> Result<(TerminalId, flume::Receiver<Option<ExitStatus>>)> {
    if services.agents.is_closing(Some(site.task)) {
        bail!("the task is closing");
    }

    let (terminals, projects) = (&services.terminals, &services.projects);
    let request = CreateTerminal {
        kind: TerminalKind::Process,
        command: Some(vec!["/bin/sh".to_owned(), "-lc".to_owned(), script]),
        cwd: Some(site.cwd.to_owned()),
        size: TERMINAL_SIZE,
        palette: TERMINAL_PALETTE,
        task: Some(site.task.terminal_key()),
    };

    let (started, finished) = (Arc::clone(projects), Arc::clone(projects));
    let (done, ended) = flume::bounded(1);
    let (task_id, record) = (site.task, site.record);
    let extras = Extras {
        env,
        on_started: Some(Box::new(move |terminal| {
            if record && let Err(error) = started.set_setup_terminal(task_id, Some(terminal)) {
                log::error!("cannot record the setup terminal: {error}");
            }
        })),
        on_exit: Some(Box::new(move |exit| {
            if record && let Err(error) = finished.finish_setup(task_id, exit.as_ref()) {
                log::error!("cannot record the end of the setup: {error}");
            }
            if done.send(exit).is_err() {
                log::debug!("nobody waits for the setup of task {}", task_id.0);
            }
        })),
        on_output: None,
        process: None,
    };

    let hub = terminals
        .create_with(request, extras)
        .context("cannot start the setup terminal")?;

    Ok((hub.id(), ended))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_command_gets_a_short_message() {
        let error = anyhow::Error::new(CommandNotFound("claude".to_owned())).context("outer");

        assert_eq!(start_failure(&error), "Command not found");
    }

    #[test]
    fn another_error_gets_the_generic_message() {
        let error = anyhow::anyhow!("cannot write /some/long/path").context("more");

        assert_eq!(start_failure(&error), "Cannot start");
    }
}
