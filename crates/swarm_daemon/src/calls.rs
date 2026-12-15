//! What the agent socket does with a call (ADR 0008): who may make it, and the work.
//!
//! The caller is found by its agent ID and token. Its role and its task, not anything
//! it sends, decide what it may do.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};
use swarm_core::store::NewMessage;
use swarm_core::{StoryPosted, WorkerCheckout, git, github};
use swarm_protocol::agent::{
    AgentRequest, AgentSummary, Call, Committed, Merged, Reply, Sent, TaskSummary, TaskUntil,
    TerminalUntil,
};
use swarm_protocol::story::{StoryGot, story_schema};
use swarm_protocol::{
    AgentId, AgentInfo, AgentKind, AgentLifecycle, AgentRole, AgentStatus, CreateTask, Event,
    MessageKind, PrDraft, TaskBranch, TaskId, TaskInfo, TerminalId, UsageWindow,
};

use crate::Services;
use crate::agent_socket::{MAX_WAITS, Slot, Throttle};
use crate::agents::{Place, Plan, Refused, STOPPED_BY_USER, lock};
use crate::messages::{Claim, check_plan_size, check_size};
use crate::processes::Spawn;
use crate::{pull_requests, stats, stories, tasks};

/// `wait` without a timeout.
const DEFAULT_WAIT_SECS: u32 = 100;

/// The longest `wait`.
const MAX_WAIT_SECS: u32 = 600;

/// How often `task_wait` looks at the tasks again.
const TASK_POLL: Duration = Duration::from_millis(100);

/// How long `swarm exit` may take to print its answer before its agent ends.
const EXIT_GRACE: Duration = Duration::from_secs(2);

/// Why a call did not return a value, in the words the agent sees.
struct Failure(String);

impl<E: Into<anyhow::Error>> From<E> for Failure {
    fn from(error: E) -> Self {
        Self(format!("{:#}", error.into()))
    }
}

fn refuse<T>(message: impl Into<String>) -> Result<T, Failure> {
    Err(Failure(message.into()))
}

type Outcome = Result<Value, Failure>;

/// What an orchestrator asked for in `spawn`, apart from the name.
struct Worker {
    kind: Option<AgentKind>,
    model: Option<String>,
    brief: String,
    own_worktree: Option<String>,
}

fn reply_with(result: impl Serialize) -> Outcome {
    Ok(serde_json::to_value(result)?)
}

/// Work that runs after the reply was written. The flag says whether the write worked.
pub(crate) type After = Box<dyn FnOnce(bool, Gone<'_>) + Send>;

/// Tells whether the caller hung up.
pub(crate) type Gone<'a> = &'a dyn Fn() -> bool;

pub(crate) struct Calls {
    services: Arc<Services>,
    /// Calls that wait (`wait`, `task_wait`, `terminal_wait`) right now.
    waits: Arc<AtomicUsize>,
    wait_warning: Throttle,
}

impl Calls {
    pub(crate) fn new(services: Arc<Services>) -> Self {
        Self {
            services,
            waits: Arc::new(AtomicUsize::new(0)),
            wait_warning: Throttle::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn hold_waits_for_test(&self, count: usize) -> Vec<Slot> {
        (0..count)
            .filter_map(|_| Slot::take(&self.waits, usize::MAX))
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn services_for_test(&self) -> &Arc<Services> {
        &self.services
    }

    /// Room for one more waiting call, so short calls and hooks always find a place.
    fn wait_slot(&self) -> Result<Slot, Failure> {
        Slot::take(&self.waits, MAX_WAITS).ok_or_else(|| {
            if self.wait_warning.allow(Instant::now()) {
                log::warn!("agent socket: {MAX_WAITS} calls wait already, a wait was refused");
            }

            Failure("too many waits".to_owned())
        })
    }

    /// Checks the caller and runs the call. A caller that is not who it says gets
    /// `Err(Refused)` so the socket can log it. The second value is work for after the
    /// reply was sent.
    pub(crate) fn handle(
        &self,
        request: AgentRequest,
        gone: Gone<'_>,
    ) -> Result<(Reply, Option<After>), Refused> {
        let caller = self
            .services
            .agents
            .authenticate(request.agent, &request.token)?;

        if request.call == Call::AgentExit {
            let agents = Arc::clone(&self.services.agents);
            let id = caller.id;
            let after: After = Box::new(move |written, gone| {
                if !written {
                    return;
                }

                // The CLI is in the agent's process group, so it waits for the hang-up.
                let deadline = Instant::now() + EXIT_GRACE;
                while !gone() && Instant::now() < deadline {
                    std::thread::park_timeout(Duration::from_millis(10));
                }

                agents.exit(id);
            });

            return Ok((Reply::success(Value::Null), Some(after)));
        }

        let mut claim = None;
        let reply = match self.run(&caller, request.call, gone, &mut claim) {
            Ok(value) => Reply::success(value),
            Err(Failure(message)) => Reply::failure(message),
        };

        let after = claim.filter(|_| reply.ok).map(|claim| -> After {
            Box::new(move |written, _| {
                if written {
                    claim.commit();
                }
            })
        });

        Ok((reply, after))
    }

    /// `claim` gets the messages a reply carries. They count as delivered once the
    /// socket wrote the reply.
    fn run(
        &self,
        caller: &AgentInfo,
        call: Call,
        gone: Gone<'_>,
        claim: &mut Option<Claim>,
    ) -> Outcome {
        match call {
            Call::Hook { event } => {
                self.services.agents.hook(caller.id, &event);

                Ok(Value::Null)
            }
            Call::Spawn {
                name,
                kind,
                model,
                brief,
                own_worktree,
            } => self.spawn(
                caller,
                &name,
                &Worker {
                    kind,
                    model,
                    brief,
                    own_worktree,
                },
            ),
            Call::Send { to, text } => self.send(caller, to, &text),
            Call::Ask { question } => {
                self.to_orchestrator(caller, MessageKind::Question, &question)
            }
            Call::Report { text } => self.to_orchestrator(caller, MessageKind::Report, &text),
            Call::Read => {
                let taken = self.services.messages.claim(caller.id)?;

                inbox(taken, claim)
            }
            Call::Wait { timeout_secs } => {
                let _slot = self.wait_slot()?;

                self.wait(caller, timeout_secs, gone, claim)
            }
            Call::Commit { message, paths } => Self::commit(caller, &message, &paths),
            Call::Merge { worker } => self.merge(caller, worker),
            Call::Stop { worker } => self.stop(caller, worker),
            Call::TaskRename { name } => self.task_rename(caller, &name),
            Call::Notify { text } => self.notify(caller, &text),
            Call::Agents => self.agents(caller),
            Call::Confirm => self.confirm(caller),
            Call::PrDraft { title, body } => self.pr_draft(caller, &title, &body),
            Call::PlanWrite { text } => self.plan_write(caller, &text),
            Call::StoryStart => self.story_start(caller),
            Call::StoryPost { json } => self.story_post(caller, &json),
            Call::StorySchema => Self::story_schema(caller),
            Call::StoryGet => self.story_get(caller),

            Call::TaskCreate {
                name,
                from,
                brief,
                kind,
            } => self.task_create(caller, name, from, brief, kind),
            Call::TaskList => self.task_list(caller),
            Call::TaskWait {
                ids,
                until,
                timeout_secs,
            } => {
                let _slot = self.wait_slot()?;

                self.task_wait(caller, &ids, until, timeout_secs, gone)
            }
            Call::RateLimits { windows } => self.rate_limits(caller, windows),
            // `handle` answers it before it gets here.
            Call::AgentExit => Ok(Value::Null),
            Call::TileGrow { agent } => self.tile_request(caller, agent, true),
            Call::TileShrink { agent } => self.tile_request(caller, agent, false),
            Call::Buzz => reply_with(stats::current(&self.services)?),

            // The size is accepted and ignored: a process terminal follows its tile.
            Call::TerminalSpawn {
                command,
                cwd,
                size: _,
                name,
            } => self.terminal_spawn(caller, command, cwd, name),
            Call::TerminalResize { id, size: _ } => {
                reply_with(self.services.processes.resize(caller, id)?)
            }
            Call::TerminalRead { id, lines } => {
                reply_with(self.services.processes.read(caller, id, lines)?)
            }
            Call::TerminalWait {
                id,
                until,
                timeout_secs,
            } => {
                let _slot = self.wait_slot()?;

                self.terminal_wait(caller, id, &until, timeout_secs, gone)
            }
            Call::TerminalKill { id, signal } => reply_with(self.services.processes.kill(
                caller,
                id,
                signal.as_deref(),
            )?),
            Call::TerminalList => reply_with(self.services.processes.list(caller)),
        }
    }

    fn started_orchestrator(caller: &AgentInfo, action: &str) -> Result<(), Failure> {
        if caller.role == AgentRole::StartOrchestrator {
            return Ok(());
        }

        refuse(format!("only the Start orchestrator can {action}"))
    }

    /// The caller's task, when the caller is a task's orchestrator.
    fn orchestrated_task(&self, caller: &AgentInfo, action: &str) -> Result<TaskInfo, Failure> {
        let (AgentRole::Orchestrator, Some(task)) = (caller.role, caller.task) else {
            return refuse(format!("only a task's orchestrator can {action}"));
        };

        if self.services.agents.is_closing(Some(task)) {
            return refuse("the task is closing");
        }

        lock(&self.services.store)
            .task(task)?
            .ok_or_else(|| Failure("the task is gone".to_owned()))
    }

    /// A worker of the caller's task, by its agent ID.
    fn worker_of(&self, caller: &AgentInfo, worker: AgentId) -> Result<AgentInfo, Failure> {
        let stored = lock(&self.services.store).agent(worker)?;

        match stored {
            Some(stored)
                if stored.info.role == AgentRole::Worker && stored.info.task == caller.task =>
            {
                Ok(stored.info)
            }
            _ => refuse(format!("agent {} is not a worker of your task", worker.0)),
        }
    }

    fn post(
        &self,
        from: &AgentInfo,
        to: &AgentInfo,
        kind: MessageKind,
        text: &str,
        delivered: bool,
    ) -> Result<Sent, Failure> {
        if !delivered {
            self.services.agents.resume_for_message(to.id)?;
        }

        let message = self.services.messages.post(&NewMessage {
            project: from.project,
            task: from.task,
            from: Some(from.id),
            to: to.id,
            kind,
            text,
            delivered,
        })?;

        if !delivered {
            self.services.agents.deliver_unread(to.id);
        }

        Ok(Sent {
            message: message.id,
        })
    }

    fn spawn(&self, caller: &AgentInfo, name: &str, worker: &Worker) -> Outcome {
        let Worker {
            kind,
            model,
            brief,
            own_worktree,
        } = worker;
        let task = self.orchestrated_task(caller, "spawn workers")?;
        if self.services.agents.is_stopped(caller.id) {
            return refuse(STOPPED_BY_USER);
        }

        if brief.trim().is_empty() {
            return refuse("a worker needs a brief");
        }
        check_size(brief)?;
        if own_worktree
            .as_deref()
            .is_some_and(|reason| reason.trim().is_empty())
        {
            return refuse(
                "state a reason for --own-worktree, or leave it out to share the task worktree",
            );
        }
        let model = model.as_deref().map(|model| model.trim().to_owned());
        if model
            .as_deref()
            .is_some_and(|model| model.is_empty() || model.starts_with('-'))
        {
            return refuse("the model is not valid");
        }

        let kind = kind.unwrap_or(caller.kind);
        let plan = self
            .services
            .agents
            .plan(kind, AgentRole::Worker)?
            .with_model(model);

        self.start_worker(caller, &task, name, plan, brief, own_worktree.is_some())
    }

    /// Makes a worker with its brief and starts it, in its own worktree or in the task's.
    fn start_worker(
        &self,
        caller: &AgentInfo,
        task: &TaskInfo,
        name: &str,
        plan: Plan,
        brief: &str,
        own_worktree: bool,
    ) -> Outcome {
        let agents = &self.services.agents;
        let register = |checkout: &WorkerCheckout| {
            agents
                .register_asked_by(
                    Some(caller.id),
                    &Place {
                        project: checkout.project,
                        task: Some(checkout.task),
                        name: &checkout.name,
                        worktree: &checkout.worktree,
                        branch: &checkout.branch,
                        ports: &checkout.ports,
                    },
                    plan,
                )
                .map_err(|error| swarm_core::Error::Invalid(format!("{error:#}")))
        };
        let prepared = if own_worktree {
            self.services.projects.create_worker(task, name, register)?
        } else {
            self.services
                .projects
                .create_shared_worker(task, name, register)?
        };
        let worker = prepared.agent.clone();

        if let Err(failure) = self.post(caller, &worker, MessageKind::Brief, brief, true) {
            agents.forget(worker.id);
            self.services.projects.discard_worker(&worker);

            return Err(failure);
        }
        agents.announce(worker.id);
        tasks::start_worker(&self.services, prepared, task, brief.to_owned());

        let worker = agents.info(worker.id).unwrap_or(worker);

        reply_with(summary(&worker))
    }

    fn story_start(&self, caller: &AgentInfo) -> Outcome {
        let task = self.orchestrated_task(caller, "start the story writer")?;
        let agents = &self.services.agents;
        if agents.is_stopped(caller.id) {
            return refuse(STOPPED_BY_USER);
        }
        if !agents.write_stories() {
            return refuse("review stories are off (Settings › General)");
        }

        let taken: Vec<String> = lock(&self.services.store)
            .list_agents(task.id)?
            .into_iter()
            .filter(|agent| agent.role == AgentRole::Worker)
            .map(|worker| worker.name)
            .collect();
        if let Some(name) = stories::busy_writer(&self.services, task.id)? {
            return refuse(format!("the story writer {name} is still working"));
        }

        let (base, head) = self.services.projects.merged_range(task.id)?;
        let refresh = self.services.projects.story(task.id)?.is_some();
        let task_brief = lock(&self.services.store).first_brief(task.id, caller.id)?;
        let brief = story_brief(&task.name, &base, &head, task_brief.as_deref(), refresh);

        let plan = agents
            .plan(caller.kind, AgentRole::Worker)?
            .into_story_writer();

        self.start_worker(caller, &task, &story_name(&taken), plan, &brief, false)
    }

    fn send(&self, caller: &AgentInfo, to: AgentId, text: &str) -> Outcome {
        match caller.role {
            AgentRole::Orchestrator => {}
            AgentRole::Worker => {
                return refuse("workers can only message their orchestrator (use ask or report)");
            }
            AgentRole::StartOrchestrator | AgentRole::Grill => {
                return refuse("only a task's orchestrator can send messages to workers");
            }
        }
        if text.trim().is_empty() {
            return refuse("the message is empty");
        }
        check_size(text)?;

        let worker = self.worker_of(caller, to)?;

        reply_with(self.post(caller, &worker, MessageKind::Task, text, false)?)
    }

    fn to_orchestrator(&self, caller: &AgentInfo, kind: MessageKind, text: &str) -> Outcome {
        let Some(task) = caller.task.filter(|_| caller.role == AgentRole::Worker) else {
            return refuse("only workers can ask or report; an orchestrator messages its workers");
        };
        if text.trim().is_empty() {
            return refuse("the message is empty");
        }
        check_size(text)?;

        let orchestrator = lock(&self.services.store)
            .list_agents(task)?
            .into_iter()
            .find(|agent| agent.role == AgentRole::Orchestrator)
            .ok_or_else(|| Failure("the task has no orchestrator".to_owned()))?;

        reply_with(self.post(caller, &orchestrator, kind, text, false)?)
    }

    fn wait(
        &self,
        caller: &AgentInfo,
        timeout_secs: Option<u32>,
        gone: Gone<'_>,
        claim: &mut Option<Claim>,
    ) -> Outcome {
        let seconds = timeout_secs.unwrap_or(DEFAULT_WAIT_SECS).min(MAX_WAIT_SECS);
        let taken = self.services.messages.wait(
            caller.id,
            Duration::from_secs(u64::from(seconds)),
            gone,
        )?;

        // A message that came in while the wait was open was left for it; give it to the
        // terminal now.
        if taken.is_empty() {
            self.services.agents.deliver_unread(caller.id);
        }

        inbox(taken, claim)
    }

    fn commit(caller: &AgentInfo, message: &str, paths: &[PathBuf]) -> Outcome {
        if caller.role == AgentRole::StartOrchestrator || caller.task.is_none() {
            return refuse("only a worker or a task's orchestrator can commit");
        }

        let commit = git::commit_paths(&caller.worktree, &caller.name, message, paths)?;

        reply_with(Committed { commit })
    }

    fn merge(&self, caller: &AgentInfo, worker: AgentId) -> Outcome {
        let task = self.orchestrated_task(caller, "merge a worker")?;
        let worker = self.worker_of(caller, worker)?;

        if worker.worktree == task.worktree {
            return refuse(format!(
                "{} works in the task worktree; nothing to merge",
                worker.name
            ));
        }

        let outcome = git::merge_branch(&task.worktree, &worker.branch)?;

        reply_with(Merged {
            merged: outcome.merged,
            conflicts: outcome.conflicts,
            output: outcome.output,
        })
    }

    /// Ends a worker the way the idle stop does: it stays resumable and tells nobody.
    fn stop(&self, caller: &AgentInfo, worker: AgentId) -> Outcome {
        self.orchestrated_task(caller, "stop a worker")?;
        let worker = self.worker_of(caller, worker)?;

        if self.services.projects.has_unmerged_work(&worker)? {
            return refuse(format!(
                "{} has its own worktree with work the task branch does not have; \
                 run `swarm merge {}` first",
                worker.name, worker.id.0
            ));
        }

        self.services.agents.stop_one(worker.id);
        let worker = self.services.agents.info(worker.id).unwrap_or(worker);

        reply_with(summary(&worker))
    }

    /// Renames the caller's task, its tab and its branch.
    fn task_rename(&self, caller: &AgentInfo, name: &str) -> Outcome {
        let task = self.orchestrated_task(caller, "rename its task")?;
        if name.trim().is_empty() {
            return refuse("a task needs a name");
        }

        let _busy = self.services.pull_requests.begin(task.id)?;

        let prefix = self.services.agents.branch_prefix();
        let renamed = self.services.projects.rename_task(task.id, name, &prefix)?;
        if renamed.branch != task.branch {
            self.services
                .agents
                .follow_branch(task.id, &task.branch, &renamed.branch);
        }
        self.services.clients.broadcast(&Event::TaskChanged {
            task: renamed.clone(),
        });

        reply_with(self.task_summary(&renamed))
    }

    /// Tells the clients that a worker's tile should be large or small. The layout decides
    /// what happens, and no agent gets a message.
    fn tile_request(&self, caller: &AgentInfo, agent: Option<AgentId>, large: bool) -> Outcome {
        let target = match caller.role {
            AgentRole::Orchestrator => {
                self.orchestrated_task(caller, "resize the tile of a worker")?;

                let Some(worker) = agent else {
                    return refuse(
                        "name one of your workers: the tile of an orchestrator never changes size",
                    );
                };

                self.worker_of(caller, worker)?.id
            }
            AgentRole::Worker => match agent {
                Some(other) if other != caller.id => {
                    return refuse("a worker can only resize its own tile");
                }
                _ => caller.id,
            },
            AgentRole::StartOrchestrator | AgentRole::Grill => {
                return refuse("only a task's orchestrator or a worker can resize a tile");
            }
        };

        self.services.clients.broadcast(&Event::TileRequest {
            agent: target,
            large,
        });

        Ok(Value::Null)
    }

    fn notify(&self, caller: &AgentInfo, text: &str) -> Outcome {
        self.orchestrated_task(caller, "notify the user")?;
        if text.trim().is_empty() {
            return refuse("the notice is empty");
        }

        self.services.agents.notify(caller.id, text.trim());

        Ok(Value::Null)
    }

    fn agents(&self, caller: &AgentInfo) -> Outcome {
        let task = self.orchestrated_task(caller, "list its workers")?;

        let workers: Vec<AgentSummary> = task
            .agents
            .iter()
            .filter(|agent| agent.role == AgentRole::Worker)
            .map(summary)
            .collect();

        reply_with(workers)
    }

    fn task_create(
        &self,
        caller: &AgentInfo,
        name: Option<String>,
        from: Option<String>,
        brief: String,
        kind: Option<AgentKind>,
    ) -> Outcome {
        Self::started_orchestrator(caller, "create tasks")?;
        if self.services.agents.is_stopped(caller.id) {
            return refuse(STOPPED_BY_USER);
        }

        if brief.trim().is_empty() {
            return refuse("a task needs a brief");
        }
        check_size(&brief)?;

        let kind = kind.unwrap_or_else(|| self.services.agents.default_kind());
        let request = CreateTask {
            project: caller.project,
            name: name.unwrap_or_default(),
            branch: TaskBranch::New { name: None, from },
            run_setup: true,
            orchestrator: Some(kind),
            first_message: Some(brief.clone()),
        };

        let services = &self.services;
        let mut created = None;
        tasks::create(services, &request, Some(caller.id), |task| {
            if let Some(orchestrator) = task
                .agents
                .iter()
                .find(|agent| agent.role == AgentRole::Orchestrator)
                && let Err(error) = services.messages.post(&NewMessage {
                    project: task.project,
                    task: Some(task.id),
                    from: Some(caller.id),
                    to: orchestrator.id,
                    kind: MessageKind::Brief,
                    text: &brief,
                    delivered: true,
                })
            {
                log::error!("cannot store the brief of task {}: {error:#}", task.id.0);
            }

            services
                .clients
                .broadcast(&Event::TaskChanged { task: task.clone() });
            created = Some(task.clone());
        })?;
        let task = created.ok_or_else(|| Failure("the task was not made".to_owned()))?;

        reply_with(self.task_summary(&task))
    }

    fn task_list(&self, caller: &AgentInfo) -> Outcome {
        Self::started_orchestrator(caller, "list the tasks")?;

        let tasks = lock(&self.services.store).list_tasks(caller.project)?;
        let summaries: Vec<TaskSummary> =
            tasks.iter().map(|task| self.task_summary(task)).collect();

        reply_with(summaries)
    }

    fn task_wait(
        &self,
        caller: &AgentInfo,
        ids: &[TaskId],
        until: TaskUntil,
        timeout_secs: Option<u32>,
        gone: Gone<'_>,
    ) -> Outcome {
        Self::started_orchestrator(caller, "wait for tasks")?;

        if ids.is_empty() {
            return refuse("name at least one task");
        }
        let seconds = timeout_secs.unwrap_or(DEFAULT_WAIT_SECS).min(MAX_WAIT_SECS);
        let deadline = Instant::now() + Duration::from_secs(u64::from(seconds));

        loop {
            let mut tasks = Vec::new();
            for id in ids {
                let task = lock(&self.services.store)
                    .task(*id)?
                    .filter(|task| task.project == caller.project)
                    .ok_or_else(|| Failure(format!("task {} is not in your project", id.0)))?;
                tasks.push(task);
            }

            let reached = tasks.iter().all(|task| match until {
                TaskUntil::Briefed => task.briefed,
                TaskUntil::Done => task_is_done(task),
            });
            if reached || Instant::now() >= deadline || gone() {
                let summaries: Vec<TaskSummary> =
                    tasks.iter().map(|task| self.task_summary(task)).collect();

                return reply_with(summaries);
            }

            std::thread::park_timeout(TASK_POLL);
        }
    }

    /// The task as agents see it, with its orchestrator as it is now.
    fn task_summary(&self, task: &TaskInfo) -> TaskSummary {
        let orchestrator = task
            .agents
            .iter()
            .find(|agent| agent.role == AgentRole::Orchestrator)
            .map(|agent| {
                self.services
                    .agents
                    .info(agent.id)
                    .unwrap_or_else(|| agent.clone())
            });

        TaskSummary {
            id: task.id,
            name: task.name.clone(),
            branch: task.branch.clone(),
            briefed: task.briefed,
            orchestrator: orchestrator.as_ref().map(summary),
        }
    }

    fn terminal_spawn(
        &self,
        caller: &AgentInfo,
        command: Vec<String>,
        cwd: Option<PathBuf>,
        name: Option<String>,
    ) -> Outcome {
        let env = self.services.projects.agent_env(caller)?;

        let summary = self.services.processes.spawn(
            caller,
            Spawn {
                command,
                cwd,
                name,
                env,
            },
        )?;

        reply_with(summary)
    }

    fn terminal_wait(
        &self,
        caller: &AgentInfo,
        id: TerminalId,
        until: &TerminalUntil,
        timeout_secs: Option<u32>,
        gone: Gone<'_>,
    ) -> Outcome {
        let seconds = timeout_secs.unwrap_or(DEFAULT_WAIT_SECS).min(MAX_WAIT_SECS);

        reply_with(self.services.processes.wait(
            caller,
            id,
            until,
            Duration::from_secs(u64::from(seconds)),
            gone,
        )?)
    }

    fn pr_draft(&self, caller: &AgentInfo, title: &str, body: &str) -> Outcome {
        let task = self.orchestrated_task(caller, "send a pull request draft")?;

        let title = github::check_title(title)?;
        if body.trim().is_empty() {
            return refuse("the description is empty");
        }
        github::check_body(body)?;
        check_size(body)?;
        self.services.projects.check_approved(task.id)?;

        pull_requests::store_draft(
            &self.services,
            task.id,
            PrDraft {
                title,
                body: body.to_owned(),
            },
        );

        Ok(Value::Null)
    }

    fn plan_write(&self, caller: &AgentInfo, text: &str) -> Outcome {
        if caller.role != AgentRole::Grill {
            return refuse("only the grill agent can write the plan");
        }
        if self.services.agents.is_stopped(caller.id) {
            return refuse(STOPPED_BY_USER);
        }
        if text.trim().is_empty() {
            return refuse("the plan needs text");
        }
        check_plan_size(text)?;

        self.services
            .projects
            .set_plan_draft(caller.project, Some(text))?;
        self.services.clients.broadcast(&Event::PlanDraftChanged {
            project: caller.project,
            text: text.to_owned(),
        });

        Ok(Value::Null)
    }

    fn story_post(&self, caller: &AgentInfo, json: &str) -> Outcome {
        let task = Self::task_of(caller, "post a story")?;
        if self.services.agents.is_stopped(caller.id) {
            return refuse(STOPPED_BY_USER);
        }

        match self.services.projects.post_story(task, caller.id, json)? {
            StoryPosted::Kept { commit } => {
                self.services
                    .clients
                    .broadcast(&Event::StoryChanged { task });

                reply_with(json!({ "commit": commit }))
            }
            StoryPosted::Refused(problems) => refuse(problems.join("\n")),
        }
    }

    fn story_schema(caller: &AgentInfo) -> Outcome {
        Self::task_of(caller, "read the story schema")?;

        reply_with(story_schema())
    }

    /// The stored story with what is out of date in it. Only the story writer reads it.
    fn story_get(&self, caller: &AgentInfo) -> Outcome {
        let task = Self::task_of(caller, "read the story")?;

        if !caller.story_writer {
            return refuse("only the story writer can read the story");
        }

        let Some(view) = self.services.projects.story_view(task)? else {
            return refuse("the task has no review story");
        };
        let story = serde_json::from_str(&view.json)?;

        reply_with(StoryGot {
            story,
            out_of_date: stories::stale_steps(&view),
            not_in_story: view.not_in_story,
        })
    }

    /// The caller's task, for a call that any agent of a task may make.
    fn task_of(caller: &AgentInfo, action: &str) -> Result<TaskId, Failure> {
        match caller.task {
            Some(task)
                if !matches!(caller.role, AgentRole::StartOrchestrator | AgentRole::Grill) =>
            {
                Ok(task)
            }
            _ => refuse(format!("only an agent of a task can {action}")),
        }
    }

    fn rate_limits(&self, caller: &AgentInfo, windows: Vec<UsageWindow>) -> Outcome {
        if caller.kind != AgentKind::ClaudeCode {
            return refuse("only Claude Code agents send rate limits");
        }

        self.services.usage.status_line(windows);

        Ok(Value::Null)
    }

    fn confirm(&self, caller: &AgentInfo) -> Outcome {
        let task = self.orchestrated_task(caller, "confirm a brief")?;

        let task = {
            let store = lock(&self.services.store);
            store.confirm_task(task.id)?;

            store
                .task(task.id)?
                .ok_or_else(|| Failure("the task is gone".to_owned()))?
        };
        self.services
            .clients
            .broadcast(&Event::TaskChanged { task });

        Ok(Value::Null)
    }
}

/// The first of `story`, `story-2`, `story-3`, ... that no worker of the task used.
fn story_name(taken: &[String]) -> String {
    std::iter::once("story".to_owned())
        .chain((2..=taken.len() + 2).map(|number| format!("story-{number}")))
        .find(|name| !taken.contains(name))
        .unwrap_or_else(|| "story".to_owned())
}

/// What the story writer is asked: the range to read and the task's own brief.
fn story_brief(
    task: &str,
    base: &str,
    head: &str,
    task_brief: Option<&str>,
    refresh: bool,
) -> String {
    let mut brief = if refresh {
        format!(
            "Refresh the review story: run `swarm story get` to read the current story with its out-of-date steps and the lines not in it. Keep every step that is not out of date as it is, with its id. Rewrite the out-of-date steps, cover the lines not in the story, and post the full story.\n\nBase: {base}\nHead: {head}"
        )
    } else {
        format!("Write the review story of task {task}.\n\nBase: {base}\nHead: {head}")
    };

    if let Some(task_brief) = task_brief {
        brief.push_str("\n\nThe task's brief:\n\n");
        brief.push_str(task_brief);
    }

    brief
}

/// The task's orchestrator stopped and no worker still runs. Its `Done` status only
/// marks the end of a turn.
fn task_is_done(task: &TaskInfo) -> bool {
    let workers_run = task.agents.iter().any(|agent| {
        agent.role == AgentRole::Worker
            && matches!(
                agent.lifecycle,
                AgentLifecycle::Starting | AgentLifecycle::Running
            )
    });

    !workers_run
        && task
            .agents
            .iter()
            .find(|agent| agent.role == AgentRole::Orchestrator)
            .is_some_and(|orchestrator| {
                matches!(
                    orchestrator.lifecycle,
                    AgentLifecycle::Stopped | AgentLifecycle::Resumable
                )
            })
}

/// The reply for a claim of messages; the claim waits for the write.
fn inbox(taken: Claim, claim: &mut Option<Claim>) -> Outcome {
    let value = reply_with(taken.messages())?;
    *claim = Some(taken);

    Ok(value)
}

/// The agent as other agents see it.
pub(crate) fn summary(info: &AgentInfo) -> AgentSummary {
    AgentSummary {
        id: info.id,
        name: info.name.clone(),
        role: info.role,
        kind: info.kind,
        model: info.model.clone(),
        status: status_word(info.status).to_owned(),
        message: info.message.clone(),
        lifecycle: info.lifecycle,
        branch: info.branch.clone(),
        worktree: info.worktree.clone(),
    }
}

fn status_word(status: AgentStatus) -> &'static str {
    match status {
        AgentStatus::Unknown => "unknown",
        AgentStatus::Idle => "idle",
        AgentStatus::Working => "working",
        AgentStatus::Done => "done",
        AgentStatus::Blocked(_) => "blocked",
        AgentStatus::Error => "error",
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn the_story_writer_takes_the_first_name_no_worker_used() {
        let taken = |names: &[&str]| {
            names
                .iter()
                .map(|name| (*name).to_owned())
                .collect::<Vec<_>>()
        };

        assert_eq!(story_name(&taken(&["a"])), "story");
        assert_eq!(story_name(&taken(&["story", "a"])), "story-2");
        assert_eq!(story_name(&taken(&["story", "story-3"])), "story-2");
    }

    #[test]
    fn the_story_brief_leaves_out_the_task_brief_when_there_is_none() {
        let brief = story_brief("Fix", "aaa", "bbb", None, false);

        assert_eq!(
            brief,
            "Write the review story of task Fix.\n\nBase: aaa\nHead: bbb"
        );
        assert!(
            story_brief("Fix", "aaa", "bbb", Some("Do it"), false)
                .ends_with("The task's brief:\n\nDo it")
        );
    }

    #[test]
    fn a_refresh_brief_names_story_get_and_keeps_the_range_and_the_task_brief() {
        let brief = story_brief("Fix", "aaa", "bbb", Some("Do it"), true);

        assert!(brief.starts_with("Refresh the review story: run `swarm story get`"));
        assert!(brief.contains("Keep every step that is not out of date as it is, with its id."));
        assert!(brief.contains("Base: aaa\nHead: bbb"));
        assert!(brief.ends_with("The task's brief:\n\nDo it"));
    }

    fn task_with_orchestrator(status: AgentStatus, lifecycle: AgentLifecycle) -> TaskInfo {
        let orchestrator = AgentInfo {
            id: AgentId(1),
            project: swarm_protocol::ProjectId(1),
            task: Some(TaskId(1)),
            role: AgentRole::Orchestrator,
            kind: AgentKind::ClaudeCode,
            model: "opus".to_owned(),
            name: "orchestrator".to_owned(),
            worktree: PathBuf::from("/repo/.worktrees/task"),
            branch: "swarm/task".to_owned(),
            terminal: None,
            status,
            message: None,
            lifecycle,
            revision: 1,
            created_at: 0,
            started_at: None,
            ended_at: None,
            story_writer: false,
        };

        TaskInfo {
            id: TaskId(1),
            project: swarm_protocol::ProjectId(1),
            name: "Task".to_owned(),
            branch: "swarm/task".to_owned(),
            base: "main".to_owned(),
            worktree: PathBuf::from("/repo/.worktrees/task"),
            ports: Vec::new(),
            setup_terminal: None,
            setup_exit: None,
            agents: vec![orchestrator],
            created_by: None,
            briefed: true,
            approved: None,
            approval_stale: false,
            closed: false,
            pr_base: "main".to_owned(),
            pull_request: None,
            close_after_merge: false,
            branch_source: swarm_protocol::BranchSource::Derived,
        }
    }

    #[test]
    fn the_end_of_a_turn_is_not_done() {
        let task = task_with_orchestrator(AgentStatus::Done, AgentLifecycle::Running);

        assert!(!task_is_done(&task));
    }

    #[test]
    fn a_task_is_done_when_its_orchestrator_stopped() {
        for lifecycle in [AgentLifecycle::Stopped, AgentLifecycle::Resumable] {
            let task = task_with_orchestrator(AgentStatus::Idle, lifecycle);

            assert!(task_is_done(&task), "{lifecycle:?}");
        }
    }

    #[test]
    fn a_task_whose_orchestrator_stopped_is_not_done_while_a_worker_runs() {
        let mut task = task_with_orchestrator(AgentStatus::Idle, AgentLifecycle::Resumable);
        for lifecycle in [AgentLifecycle::Starting, AgentLifecycle::Running] {
            let mut worker = task.agents[0].clone();
            worker.id = AgentId(2);
            worker.role = AgentRole::Worker;
            worker.lifecycle = lifecycle;
            task.agents.truncate(1);
            task.agents.push(worker);

            assert!(!task_is_done(&task), "{lifecycle:?}");
        }
    }

    #[test]
    fn a_task_whose_orchestrator_and_workers_stopped_is_done() {
        let mut task = task_with_orchestrator(AgentStatus::Idle, AgentLifecycle::Resumable);
        let mut worker = task.agents[0].clone();
        worker.id = AgentId(2);
        worker.role = AgentRole::Worker;
        worker.lifecycle = AgentLifecycle::Resumable;
        task.agents.push(worker);

        assert!(task_is_done(&task));
    }
}
