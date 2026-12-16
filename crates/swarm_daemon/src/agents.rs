//! The agents the daemon runs: their rows, tokens, status and first message.
//!
//! The row is written before the process starts (ADR 0005). Every change goes to
//! SQLite and to every connected app client as [`Event::AgentChanged`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use serde_json::Value;
use swarm_core::adapters::{self, LaunchSpec, Session};
use swarm_core::agents::{StatusMerge, exit_failure, is_trust_prompt, new_session_id, new_token};
use swarm_core::git;
use swarm_core::github::Github;
use swarm_core::prompts::{self, Harness, PromptFile};
use swarm_core::store::{NewAgent, NewMessage, Store, unix_millis};
use swarm_core::task_env;
use swarm_protocol::agent::render_inbox;
use swarm_protocol::{
    AgentId, AgentInfo, AgentKind, AgentLifecycle, AgentRole, AgentStatus, CreateTerminal, Event,
    MessageKind, Notice, NoticeKind, ProjectId, TaskId, TaskInfo, TerminalId, TerminalKind,
};
use swarm_settings::Settings;
use swarm_term::{ExitStatus, ProgramState, Row, TerminalInput, TerminalOutput};

use crate::hub::{Clients, Extras, Hub, Terminals};
use crate::messages::Messages;
use crate::processes::{Processes, exit_text};
use crate::tasks::{TERMINAL_PALETTE, TERMINAL_SIZE};

/// How long the first message waits for a ready signal before it looks at the agent.
const FIRST_MESSAGE_PATIENCE: Duration = Duration::from_secs(60);

/// After `SessionStart`, how long to wait for an OSC 7501 report before going ahead.
const SESSION_START_GRACE: Duration = Duration::from_secs(2);

/// The orchestrator hears at most once in this time that the user typed into a worker.
const USER_INPUT_INTERVAL: Duration = Duration::from_secs(30);

/// Terminal UIs treat an Enter that follows text at once as part of a paste.
const ENTER_DELAY: Duration = Duration::from_millis(150);

/// How often a paste that waits for a prompt to go away looks at the agent.
const BLOCKED_POLL: Duration = Duration::from_millis(200);

/// A line the user began holds messages back until they send it or this long after the
/// last key.
const DRAFT_PATIENCE: Duration = Duration::from_secs(60);

/// How often the daemon looks for agents that rested long enough to stop.
const IDLE_CHECK: Duration = Duration::from_secs(60);

/// How long "ready for review" waits for a story before it goes out without one.
const STORY_WAIT: Duration = Duration::from_mins(20);

/// How often a hold that timed out looks again for a chance to send the notice.
const STORY_RECHECK: Duration = Duration::from_mins(1);

/// Why an agent that the user stopped cannot start more agents.
pub(crate) const STOPPED_BY_USER: &str = "the user stopped you, so nothing new starts";

pub(crate) struct AgentConfig {
    /// `<data>/agents/<id>/` holds each agent's files.
    pub(crate) data_dir: PathBuf,
    /// The agent socket, as `SWARM_SOCKET`.
    pub(crate) socket: PathBuf,
    /// `None` when there is no home folder: the defaults apply.
    pub(crate) settings: Option<PathBuf>,
    /// The `swarm` binary the hooks run.
    pub(crate) swarm: PathBuf,
    /// Where `gh` is: agents get it, and Swarm's own bin folder, on their `PATH`.
    pub(crate) github: Github,
}

/// Where an agent works and what it is called.
pub(crate) struct Place<'a> {
    pub(crate) project: ProjectId,
    /// `None` for a Start orchestrator.
    pub(crate) task: Option<TaskId>,
    pub(crate) name: &'a str,
    pub(crate) worktree: &'a Path,
    pub(crate) branch: &'a str,
    pub(crate) ports: &'a [u16],
}

impl<'a> Place<'a> {
    /// The place of a task's orchestrator: the task worktree and branch.
    pub(crate) fn of_task(task: &'a TaskInfo) -> Self {
        Self {
            project: task.project,
            task: Some(task.id),
            name: "orchestrator",
            worktree: &task.worktree,
            branch: &task.branch,
            ports: &[],
        }
    }
}

/// What the settings say about one agent, read when its task is made.
#[derive(Debug, Clone)]
pub(crate) struct Plan {
    kind: AgentKind,
    role: AgentRole,
    model: String,
    command: String,
    skip_permissions: bool,
    max_agents_per_task: u32,
    max_agents_total: u32,
    /// A worker that writes the review story of the task.
    story_writer: bool,
}

impl Plan {
    /// Uses `model` instead of the one from the settings.
    pub(crate) fn with_model(mut self, model: Option<String>) -> Self {
        if let Some(model) = model {
            self.model = model;
        }

        self
    }

    /// Makes the agent a story writer: a worker with the `story.md` prompt.
    pub(crate) fn into_story_writer(mut self) -> Self {
        self.story_writer = true;

        self
    }
}

/// Runs once, after the first message was pasted and Enter was sent.
pub(crate) type AfterFirstMessage = Box<dyn FnOnce() + Send>;

/// What it takes to start a registered agent.
pub(crate) struct Start {
    pub(crate) agent: AgentId,
    pub(crate) task_name: String,
    pub(crate) env: Vec<(String, String)>,
    pub(crate) first_message: Option<String>,
    /// Never runs when the agent fails to start or ends before its first message.
    pub(crate) after_first_message: Option<AfterFirstMessage>,
}

/// The agent's CLI is not on the path or in the usual folders.
#[derive(Debug)]
pub(crate) struct CommandNotFound(pub(crate) String);

impl std::fmt::Display for CommandNotFound {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "cannot find {}", self.0)
    }
}

impl std::error::Error for CommandNotFound {}

/// The agent id or token did not match a live agent.
#[derive(Debug)]
pub(crate) struct Refused;

#[expect(
    clippy::struct_excessive_bools,
    reason = "independent flags, not one state"
)]
struct Live {
    info: AgentInfo,
    plan: Plan,
    token: String,
    merge: StatusMerge,
    session_id: Option<String>,
    /// A hook carried the session ID, so the conversation exists.
    session_confirmed: bool,
    /// The screen text, kept only while nothing else has reported (trust dialog check).
    screen: Option<ScreenText>,
    ready: Option<flume::Sender<Ready>>,
    /// Unread messages may be pasted: the first message went in, or there is none.
    delivery_open: bool,
    /// The agent asked to end its session: it stops for good instead of resuming.
    stop_requested: bool,
    /// The user stopped it: it can still resume, and the orchestrator is not told.
    stopped_by_user: bool,
    typing: UserTyping,
    rest: RestClock,
    /// One paste at a time, so two deliveries never interleave in the terminal.
    paste: Arc<Mutex<()>>,
}

/// Since when an agent has been idle or done without a break.
#[derive(Default)]
struct RestClock {
    since: Option<Instant>,
}

impl RestClock {
    /// Starts on the first resting status and resets on any other.
    fn observe(&mut self, resting: bool, now: Instant) {
        if !resting {
            self.since = None;
        } else if self.since.is_none() {
            self.since = Some(now);
        }
    }

    /// A rest that goes on begins again at `now`: the user is at the terminal.
    fn restart(&mut self, now: Instant) {
        if self.since.is_some() {
            self.since = Some(now);
        }
    }

    /// `minutes` of `0` means never.
    fn is_over(&self, now: Instant, minutes: u32) -> bool {
        let limit = Duration::from_secs(u64::from(minutes) * 60);

        minutes > 0
            && self
                .since
                .is_some_and(|since| now.saturating_duration_since(since) >= limit)
    }
}

/// Follows what the user types into an agent's terminal.
#[derive(Default)]
struct UserTyping {
    /// Workers only: the user typed since the orchestrator last heard.
    typed: bool,
    told_at: Option<Instant>,
    /// When the user last typed into a line they have not sent yet.
    draft_at: Option<Instant>,
    /// A thread waits for the draft to end and then delivers again.
    retry_pending: bool,
}

fn types_text(key: &swarm_term::Key) -> bool {
    key.text.is_some() && !key.modifiers.control && !key.modifiers.command
}

impl UserTyping {
    /// Follows the line the user writes. Returns true when this input sent a line
    /// they had begun.
    fn track_draft(&mut self, input: &TerminalInput, now: Instant) -> bool {
        const BREAKS: [char; 2] = ['\r', '\n'];

        let (written, sent) = match input {
            // Shift or Alt with Enter adds a line to the draft.
            TerminalInput::Key(key)
                if matches!(key.name.as_str(), "enter" | "return")
                    && !key.modifiers.shift
                    && !key.modifiers.alt =>
            {
                (false, true)
            }
            TerminalInput::Key(key) => (types_text(key), false),
            TerminalInput::Text(text) | TerminalInput::Paste(text) => (
                text.rsplit(BREAKS)
                    .next()
                    .is_some_and(|last| !last.is_empty()),
                text.contains(BREAKS),
            ),
            _ => return false,
        };

        if written {
            self.draft_at = Some(now);

            return false;
        }

        sent && self.draft_at.take().is_some()
    }

    /// How long the draft still holds messages back.
    fn draft_remaining(&self, now: Instant) -> Option<Duration> {
        let age = now.saturating_duration_since(self.draft_at?);

        DRAFT_PATIENCE
            .checked_sub(age)
            .filter(|left| !left.is_zero())
    }

    fn drafting(&self, now: Instant) -> bool {
        self.draft_remaining(now).is_some()
    }

    /// True once per wait: the caller starts the thread that retries.
    fn begin_retry(&mut self) -> bool {
        !std::mem::replace(&mut self.retry_pending, true)
    }

    /// Returns true on the first Enter after typing, unless the orchestrator heard
    /// less than [`USER_INPUT_INTERVAL`] ago.
    fn observe(&mut self, input: &TerminalInput, now: Instant) -> bool {
        let (typed, enter) = match input {
            TerminalInput::Key(key) if matches!(key.name.as_str(), "enter" | "return") => {
                (false, true)
            }
            TerminalInput::Key(key) => (types_text(key), false),
            TerminalInput::Text(text) | TerminalInput::Paste(text) => (
                !text.trim_end_matches(['\r', '\n']).is_empty(),
                text.ends_with(['\r', '\n']),
            ),
            _ => return false,
        };

        self.typed |= typed;
        if !enter || !std::mem::take(&mut self.typed) {
            return false;
        }

        if self
            .told_at
            .is_some_and(|told| now.duration_since(told) < USER_INPUT_INTERVAL)
        {
            return false;
        }
        self.told_at = Some(now);

        true
    }
}

/// What tells the first message that the agent can take input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ready {
    /// An OSC 7501 `idle` report.
    Idle,
    /// The `SessionStart` hook: only a fallback for a program without OSC 7501.
    SessionStart,
}

/// What the first message needs to know when the agent gives no signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Waiting {
    /// The agent exited.
    Gone,
    /// The agent waits for the user, for example on a trust dialog.
    Blocked,
    Other,
}

impl Live {
    /// Whether unread messages may be typed into the agent now: its state allows it and
    /// the user is not in the middle of a line.
    fn takes_messages(&self, now: Instant) -> bool {
        self.accepts_messages() && !self.typing.drafting(now)
    }

    /// Claude Code queues what is typed during a turn. Codex is not known to, so it
    /// waits for idle. A blocked agent never gets text: its prompt would take it.
    fn accepts_messages(&self) -> bool {
        if !self.delivery_open {
            return false;
        }

        match self.merge.status() {
            AgentStatus::Idle | AgentStatus::Done => true,
            AgentStatus::Working => self.info.kind == AgentKind::ClaudeCode,
            AgentStatus::Unknown | AgentStatus::Blocked(_) | AgentStatus::Error => false,
        }
    }

    /// An agent with a confirmed session that nobody ended for good can resume.
    fn ended_lifecycle(&self) -> AgentLifecycle {
        if !self.stop_requested && self.session_id.is_some() && self.session_confirmed {
            AgentLifecycle::Resumable
        } else {
            AgentLifecycle::Stopped
        }
    }

    /// Call after every change of the status. A notice shows as blocked, so it breaks
    /// the rest.
    fn track_rest(&mut self, now: Instant) {
        let resting = matches!(self.merge.status(), AgentStatus::Idle | AgentStatus::Done);

        self.rest.observe(resting, now);
    }

    /// Whether the agent stops for resting too long. The Start orchestrator, the grill
    /// agent, an agent with a process terminal of its own, an orchestrator whose workers
    /// run (their task is in `supervising`) and an agent whose user types keep running.
    fn stops_when_idle(
        &self,
        now: Instant,
        minutes: u32,
        busy: &HashSet<AgentId>,
        supervising: &HashSet<TaskId>,
    ) -> bool {
        let leads_workers = self.info.role == AgentRole::Orchestrator
            && self
                .info
                .task
                .is_some_and(|task| supervising.contains(&task));

        !matches!(
            self.info.role,
            AgentRole::StartOrchestrator | AgentRole::Grill
        ) && !busy.contains(&self.info.id)
            && !leads_workers
            && !self.stopped_by_user
            && !self.typing.drafting(now)
            && self.rest.is_over(now, minutes)
    }

    fn signal_ready(&self, ready: Ready) {
        if let Some(sender) = &self.ready
            && sender.send(ready).is_err()
        {
            log::debug!("agent {} has no first message waiting", self.info.id.0);
        }
    }

    /// Returns true when the screen showed the trust dialog and the status changed.
    fn watch_screen(&mut self, output: &TerminalOutput) -> bool {
        if !self.merge.is_silent() {
            self.screen = None;

            return false;
        }

        let Some(screen) = &mut self.screen else {
            return false;
        };
        screen.apply(output);

        is_trust_prompt(&screen.text()) && self.merge.trust_prompt_visible()
    }
}

pub(crate) struct Agents {
    config: AgentConfig,
    store: Arc<Mutex<Store>>,
    terminals: Arc<Terminals>,
    clients: Arc<Clients>,
    messages: Arc<Messages>,
    live: Mutex<HashMap<AgentId, Live>>,
    /// Told when an agent's process ended.
    on_end: Mutex<Vec<EndObserver>>,
    /// Tasks being closed: nothing new starts in them, and their agents end quietly.
    closing: Mutex<HashSet<TaskId>>,
    /// Projects being removed: nothing new starts in them.
    removing: Mutex<HashSet<ProjectId>>,
    /// When each task last told the user it is ready for review. In memory only.
    reviews: Mutex<HashMap<TaskId, ReviewWatch>>,
    /// Decides what happens when a task is ready for review. Without one, the notice goes out.
    on_ready: Mutex<Option<ReadyHook>>,
    /// How long a held "ready for review" waits for the story.
    story_wait: Mutex<Duration>,
    /// The daemon is stopping, so agents that end are not broken.
    shutting_down: AtomicBool,
    /// The last settings error that was logged, so one error is logged once.
    settings_error: Mutex<Option<String>>,
    /// The warnings of the last settings read, for the same reason.
    settings_warnings: Mutex<Vec<String>>,
}

/// Held while a project is removed; dropping it lets the project take agents again.
pub(crate) struct Removing<'a> {
    agents: &'a Agents,
    project: ProjectId,
}

impl Drop for Removing<'_> {
    fn drop(&mut self) {
        lock(&self.agents.removing).remove(&self.project);
    }
}

/// Follows one task to tell when it is ready for review.
#[derive(Default)]
struct ReviewWatch {
    /// The orchestrator is idle or done.
    resting: bool,
    /// The orchestrator began to rest while it asked the user for a decision.
    asked: bool,
    /// The round is claimed: the notice is out or being decided. No worker has worked since.
    sent: bool,
    /// Counts the claims, so a slow check of an older round can tell it is stale.
    claim: u64,
    /// Whether a review story holds the notice back.
    story: StoryHold,
    /// When the wait for the story ends. From then on a busy story writer and an
    /// unanswered ask do not hold the notice back.
    deadline: Option<Instant>,
    /// Whether the orchestrator's own work is what the user reviews.
    swarm: Swarm,
    /// The head of the Merged diff the last notice was for.
    head: Option<String>,
}

/// Whether a task has workers.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Swarm {
    #[default]
    WithWorkers,
    /// No worker besides story writers.
    Workerless,
}

/// The swarm is ready for review: the orchestrator rests and every worker is done.
#[derive(Clone)]
pub(crate) struct ReviewReady {
    pub(crate) task: TaskId,
    pub(crate) orchestrator: AgentInfo,
    pub(crate) name: String,
    /// The claim of the watch this value was made for.
    pub(crate) claim: u64,
    /// Whether the task has workers. Without workers the hook checks for new commits.
    pub(crate) swarm: Swarm,
    /// The head of the Merged diff this notice is for. Set by the hook, for a task
    /// without workers.
    pub(crate) head: Option<String>,
}

type ReadyHook = Arc<dyn Fn(ReviewReady) + Send + Sync>;

/// Where the review story of a task stands. The number is the fingerprint of the Merged
/// diff the story was asked for.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum StoryHold {
    #[default]
    NotAsked,
    /// Asked, and the orchestrator has not acted on it yet.
    Waiting(u64),
    /// The orchestrator acted, or a worker worked. The next rest is not held.
    Asked(u64),
}

impl ReviewWatch {
    /// An orchestrator that asked for a decision is not ready: it is asked again the
    /// next time it begins to rest.
    fn orchestrator_changed(&mut self, rests: bool, asking: bool) {
        if rests && !self.resting {
            self.asked = asking;
        }
        if !rests {
            self.asked = false;
            if self.swarm == Swarm::Workerless {
                self.sent = false;
            }
            if let StoryHold::Waiting(fingerprint) = self.story {
                self.story = StoryHold::Asked(fingerprint);
            }
        }

        self.resting = rests;
    }

    /// The orchestrator rests and the user has not heard yet, so only a worker can still
    /// hold the notice back.
    fn may_be_ready(&self, now: Instant) -> bool {
        let waiting = matches!(self.story, StoryHold::Waiting(_)) && !self.overdue(now);

        self.resting && !self.asked && !self.sent && !waiting
    }

    /// The wait for the story is over.
    fn overdue(&self, now: Instant) -> bool {
        self.deadline.is_some_and(|deadline| now >= deadline)
    }

    /// The claim of `ready` is the current one and the orchestrator still rests.
    fn holds(&self, claim: u64) -> bool {
        self.claim == claim && self.sent && self.resting
    }

    /// Turns a current claim into a wait for the story of `fingerprint`.
    fn hold(&mut self, claim: u64, fingerprint: u64, deadline: Instant) -> bool {
        if !self.holds(claim) {
            return false;
        }

        self.sent = false;
        self.story = StoryHold::Waiting(fingerprint);
        self.deadline = Some(deadline);

        true
    }

    /// The notice of `claim` is still due and the story of `fingerprint` still holds it.
    fn waits_for(&self, claim: u64, fingerprint: u64) -> bool {
        let held = matches!(
            self.story,
            StoryHold::Waiting(held) | StoryHold::Asked(held) if held == fingerprint
        );

        self.claim == claim && !self.sent && held
    }

    /// The notice goes out after the wait for the story: the ask counts as answered.
    fn time_out(&mut self) {
        self.deadline = None;
        if let StoryHold::Waiting(fingerprint) = self.story {
            self.story = StoryHold::Asked(fingerprint);
        }
    }

    /// A worker works, so the next time the swarm rests is news again. The work of a
    /// story writer is no news for a task without workers.
    fn worker_worked(&mut self, story_writer: bool) {
        if !(story_writer && self.swarm == Swarm::Workerless) {
            self.sent = false;
        }
        if let StoryHold::Waiting(fingerprint) = self.story {
            self.story = StoryHold::Asked(fingerprint);
        }
    }
}

/// Every worker of the task is done or ended. A story writer does not count when
/// `ignore_writers` is set.
fn workers_done(agents: &[AgentInfo], ignore_writers: bool) -> bool {
    agents
        .iter()
        .filter(|agent| agent.role == AgentRole::Worker)
        .all(|worker| (ignore_writers && worker.story_writer) || !worker.is_busy())
}

/// The task has no worker besides story writers.
fn workerless(agents: &[AgentInfo]) -> bool {
    !agents
        .iter()
        .any(|agent| agent.role == AgentRole::Worker && !agent.story_writer)
}

/// Gets the agent and whether the user stopped it.
type EndObserver = Box<dyn Fn(AgentId, bool) + Send + Sync>;

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Agents {
    pub(crate) fn new(
        config: AgentConfig,
        store: Arc<Mutex<Store>>,
        terminals: Arc<Terminals>,
        clients: Arc<Clients>,
        messages: Arc<Messages>,
    ) -> Arc<Self> {
        Arc::new(Self {
            config,
            store,
            terminals,
            clients,
            messages,
            live: Mutex::default(),
            on_end: Mutex::default(),
            closing: Mutex::default(),
            removing: Mutex::default(),
            reviews: Mutex::default(),
            on_ready: Mutex::default(),
            story_wait: Mutex::new(STORY_WAIT),
            shutting_down: AtomicBool::new(false),
            settings_error: Mutex::default(),
            settings_warnings: Mutex::default(),
        })
    }

    /// Starts closing the task. False when it is closing already.
    pub(crate) fn begin_close(&self, task: TaskId) -> bool {
        lock(&self.reviews).remove(&task);

        lock(&self.closing).insert(task)
    }

    /// The daemon is about to stop its terminals: no agent that ends then is broken.
    pub(crate) fn begin_shutdown(&self) {
        self.shutting_down
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// The close failed; the task takes new agents again.
    pub(crate) fn abort_close(&self, task: TaskId) {
        lock(&self.closing).remove(&task);
    }

    /// Starts removing the project: no agent registers or starts and no terminal of its
    /// Start tab or tasks starts until the guard drops. None when the project is being
    /// removed already.
    pub(crate) fn begin_remove(&self, project: ProjectId) -> Option<Removing<'_>> {
        let begun = lock(&self.removing).insert(project);

        begun.then(|| Removing {
            agents: self,
            project,
        })
    }

    pub(crate) fn is_removing(&self, project: ProjectId) -> bool {
        lock(&self.removing).contains(&project)
    }

    /// Like [`Self::is_closing`], for the `task` key of a terminal.
    pub(crate) fn is_closing_key(&self, key: Option<&str>) -> bool {
        key.is_some_and(|key| {
            lock(&self.closing)
                .iter()
                .any(|task| task.terminal_key() == key)
        })
    }

    /// True for the `task` key of the Start tab or of a task of a project that is being
    /// removed.
    pub(crate) fn is_removing_key(&self, key: Option<&str>) -> bool {
        let Some(key) = key else {
            return false;
        };
        let removing: Vec<ProjectId> = lock(&self.removing).iter().copied().collect();
        if removing.is_empty() {
            return false;
        }

        if removing
            .iter()
            .any(|project| start_key(*project) == key || grill_key(*project) == key)
        {
            return true;
        }

        let Some(task) = key
            .strip_prefix("task:")
            .and_then(|id| id.parse().ok())
            .map(TaskId)
        else {
            return false;
        };

        match lock(&self.store).task_including_closed(task) {
            Ok(task) => task.is_some_and(|task| removing.contains(&task.project)),
            Err(error) => {
                log::error!("cannot find task {}: {error}", task.0);

                false
            }
        }
    }

    pub(crate) fn is_closing(&self, task: Option<TaskId>) -> bool {
        task.is_some_and(|task| lock(&self.closing).contains(&task))
    }

    /// Marks the live agents of the task as stopped on purpose, so their end counts as
    /// `Stopped` and tells nobody. Returns the terminals of those that run. An agent
    /// that never started ends here.
    pub(crate) fn stop_task_agents(&self, task: TaskId) -> Vec<TerminalId> {
        self.mark_stopped(
            |agent| agent.info.task == Some(task),
            |agent| agent.stop_requested = true,
        )
    }

    /// Stops the project's Start orchestrator for good, as the user's choice: it ends
    /// `Stopped`, tells nobody and can start nothing new. Returns its terminal if it runs.
    pub(crate) fn stop_start_agents(&self, project: ProjectId) -> Vec<TerminalId> {
        self.stop_project_agents(project, AgentRole::StartOrchestrator)
    }

    /// Like [`Self::stop_start_agents`], for the project's grill agent.
    pub(crate) fn stop_grill_agents(&self, project: ProjectId) -> Vec<TerminalId> {
        self.stop_project_agents(project, AgentRole::Grill)
    }

    fn stop_project_agents(&self, project: ProjectId, role: AgentRole) -> Vec<TerminalId> {
        self.mark_stopped(
            |agent| agent.info.project == project && agent.info.role == role,
            |agent| {
                agent.stop_requested = true;
                agent.stopped_by_user = true;
            },
        )
    }

    /// Stops every live agent as the user's choice: one with a confirmed session ends
    /// `Resumable`, and no orchestrator is told. Returns once the kills are sent.
    pub(crate) fn stop_all(&self) {
        let terminals = self.mark_stopped(|_| true, |agent| agent.stopped_by_user = true);

        self.kill(terminals);
    }

    /// Stops the agents that rested `minutes` or longer, the way the user's stop does:
    /// one with a confirmed session ends `Resumable`, and no orchestrator is told.
    /// `busy` holds the agents with a process terminal; `0` minutes stops none.
    /// Returns the stopped agents.
    pub(crate) fn stop_idle(
        &self,
        now: Instant,
        minutes: u32,
        busy: &HashSet<AgentId>,
    ) -> Vec<AgentId> {
        let due: Vec<AgentId> = {
            let live = lock(&self.live);
            let supervising: HashSet<TaskId> = live
                .values()
                .filter(|agent| {
                    agent.info.role == AgentRole::Worker
                        && matches!(
                            agent.info.lifecycle,
                            AgentLifecycle::Starting | AgentLifecycle::Running
                        )
                })
                .filter_map(|agent| agent.info.task)
                .collect();

            live.values()
                .filter(|agent| agent.stops_when_idle(now, minutes, busy, &supervising))
                .map(|agent| agent.info.id)
                .collect()
        };
        let stopping: Vec<AgentId> = due.into_iter().filter(|id| !self.has_mail(*id)).collect();
        if stopping.is_empty() {
            return stopping;
        }

        let terminals = self.mark_stopped(
            |agent| stopping.contains(&agent.info.id),
            |agent| agent.stopped_by_user = true,
        );
        self.kill(terminals);

        stopping
    }

    /// Stops one agent the way [`Agents::stop_idle`] does: with a confirmed session it
    /// ends `Resumable`, and no orchestrator is told.
    pub(crate) fn stop_one(&self, id: AgentId) {
        let terminals = self.mark_stopped(
            |agent| agent.info.id == id,
            |agent| agent.stopped_by_user = true,
        );

        self.kill(terminals);
    }

    /// The agents of the task that worked on branch `from` now work on `to`.
    pub(crate) fn follow_branch(&self, task: TaskId, from: &str, to: &str) {
        let followers: Vec<AgentId> = lock(&self.live)
            .values()
            .filter(|agent| agent.info.task == Some(task) && agent.info.branch == from)
            .map(|agent| agent.info.id)
            .collect();

        for id in followers {
            self.update(id, |agent| {
                to.clone_into(&mut agent.info.branch);

                true
            });
        }
    }

    /// True when the agent has unread messages or sits in a `wait` that takes them.
    /// A store error counts as mail: the agent keeps running.
    fn has_mail(&self, id: AgentId) -> bool {
        if self.messages.is_waiting(id) {
            return true;
        }

        lock(&self.store).has_unread(id).unwrap_or_else(|error| {
            log::error!("cannot check agent {} for messages: {error}", id.0);

            true
        })
    }

    /// Checks for agents that rested too long every [`IDLE_CHECK`], on a thread of its
    /// own. The setting is read each time, so a change applies without a restart.
    pub(crate) fn watch_idle(self: &Arc<Self>, processes: Arc<Processes>) {
        let agents = Arc::clone(self);
        let spawned = thread::Builder::new()
            .name("idle-stop".into())
            .spawn(move || {
                loop {
                    sleep_for(IDLE_CHECK);

                    let minutes = agents.settings().agents.idle_stop_minutes;
                    let stopped =
                        agents.stop_idle(Instant::now(), minutes, &processes.running_owners());
                    if !stopped.is_empty() {
                        log::info!("stopped {} idle agents", stopped.len());
                    }
                }
            });

        if let Err(error) = spawned {
            log::error!("cannot start the idle stop thread: {error}");
        }
    }

    fn kill(&self, terminals: Vec<TerminalId>) {
        for hub in terminals
            .into_iter()
            .filter_map(|terminal| self.terminals.get(terminal))
        {
            hub.send_input(TerminalInput::Kill);
        }
    }

    /// Runs `mark` on the live agents `pick` chooses. Returns the terminals of those
    /// that run. An agent that never started ends here, as `Stopped`.
    fn mark_stopped(
        &self,
        pick: impl Fn(&Live) -> bool,
        mark: impl Fn(&mut Live),
    ) -> Vec<TerminalId> {
        let mut terminals = Vec::new();
        let mut unstarted = Vec::new();

        {
            let mut live = lock(&self.live);
            for agent in live.values_mut().filter(|agent| pick(agent)) {
                mark(agent);
                match agent.info.terminal {
                    Some(terminal) => terminals.push(terminal),
                    None => unstarted.push(agent.info.id),
                }
            }
        }

        for id in unstarted {
            let Some(mut agent) = lock(&self.live).remove(&id) else {
                continue;
            };

            agent.info.lifecycle = agent.ended_lifecycle();
            agent.info.ended_at = Some(unix_millis());
            self.publish(&mut agent);
        }

        terminals
    }

    /// How many agents start or run, the same ones the app counts as running.
    pub(crate) fn running_count(&self) -> u32 {
        let running = lock(&self.live)
            .values()
            .filter(|agent| {
                matches!(
                    agent.info.lifecycle,
                    AgentLifecycle::Starting | AgentLifecycle::Running
                )
            })
            .count();

        u32::try_from(running).unwrap_or(u32::MAX)
    }

    /// True while an agent of the task still has a live entry.
    pub(crate) fn has_live(&self, task: TaskId) -> bool {
        lock(&self.live)
            .values()
            .any(|agent| agent.info.task == Some(task))
    }

    /// True while the project's Start orchestrator or grill agent still has a live entry.
    pub(crate) fn has_live_start_or_grill(&self, project: ProjectId) -> bool {
        lock(&self.live).values().any(|agent| {
            agent.info.project == project
                && matches!(
                    agent.info.role,
                    AgentRole::StartOrchestrator | AgentRole::Grill
                )
        })
    }

    /// True while the project's grill agent still has a live entry.
    pub(crate) fn has_live_grill(&self, project: ProjectId) -> bool {
        lock(&self.live)
            .values()
            .any(|agent| agent.info.project == project && agent.info.role == AgentRole::Grill)
    }

    /// Calls `observer` for every agent whose process ends.
    pub(crate) fn on_end(&self, observer: EndObserver) {
        lock(&self.on_end).push(observer);
    }

    /// The settings. A file that cannot be read gives the defaults, so agents keep
    /// starting; the error is logged once.
    fn settings(&self) -> Settings {
        let Some(path) = &self.config.settings else {
            return Settings::default();
        };

        match swarm_settings::load_with_warnings(path) {
            Ok((settings, warnings)) => {
                *lock(&self.settings_error) = None;
                if self.note_warnings(&warnings) {
                    for warning in &warnings {
                        log::warn!("{}: {warning}", path.display());
                    }
                }

                settings
            }
            Err(error) => {
                let text = error.to_string();

                let mut last = lock(&self.settings_error);
                if last.as_deref() != Some(text.as_str()) {
                    log::warn!("cannot read the settings, using the defaults: {text}");
                    *last = Some(text);
                }

                Settings::default()
            }
        }
    }

    /// Remembers the warnings. True when they differ from the last ones, so the caller
    /// logs each distinct set once; a file without warnings forgets them.
    fn note_warnings(&self, warnings: &[String]) -> bool {
        let mut last = lock(&self.settings_warnings);
        if last.as_slice() == warnings {
            return false;
        }

        warnings.clone_into(&mut last);

        !warnings.is_empty()
    }

    /// Reads the settings. Call it before anything is created, so a missing CLI fails
    /// the request early.
    pub(crate) fn plan(&self, kind: AgentKind, role: AgentRole) -> Result<Plan> {
        let settings = self.settings();

        let command = settings.agents.cli(kind).command.clone();
        Self::find_command(&command)?;

        Ok(Plan {
            kind,
            role,
            model: settings.agents.model(kind, role).to_owned(),
            command,
            skip_permissions: settings.agents.skip_permissions,
            max_agents_per_task: settings.agents.max_agents_per_task,
            max_agents_total: settings.agents.max_agents_total,
            story_writer: false,
        })
    }

    /// Looks the CLI up as a shell would.
    fn find_command(command: &str) -> Result<PathBuf, CommandNotFound> {
        let home = std::env::var_os("HOME").map(PathBuf::from);

        adapters::find_command(
            command,
            std::env::var_os("PATH").as_deref(),
            home.as_deref(),
        )
        .ok_or_else(|| CommandNotFound(command.to_owned()))
    }

    /// The start of the branch of a new task, from the settings.
    pub(crate) fn branch_prefix(&self) -> String {
        self.settings().tasks.branch_prefix
    }

    /// Whether a finished task gets a review story.
    pub(crate) fn write_stories(&self) -> bool {
        self.settings().review.write_stories
    }

    /// The agent kind the settings pick for orchestrators.
    pub(crate) fn default_kind(&self) -> AgentKind {
        self.settings().agents.orchestrator.into()
    }

    /// Writes the agent's row and makes it known to the agent socket. Nothing runs yet.
    pub(crate) fn register(&self, place: &Place<'_>, plan: Plan) -> Result<AgentInfo> {
        self.register_asked_by(None, place, plan)
    }

    /// Like [`Self::register`], for an agent that `asker` asked for, if one did. It
    /// refuses when the user stopped the asker. The check and the new entry are one
    /// step, so a Stop all either stops the new agent or finds the asker marked.
    pub(crate) fn register_asked_by(
        &self,
        asker: Option<AgentId>,
        place: &Place<'_>,
        plan: Plan,
    ) -> Result<AgentInfo> {
        if let Some(reason) = self.place_refusal(place) {
            bail!(reason);
        }
        if asker.is_some_and(|asker| self.is_stopped(asker)) {
            bail!(STOPPED_BY_USER);
        }

        let session_id = match plan.kind {
            AgentKind::ClaudeCode => Some(new_session_id().context("cannot make a session ID")?),
            AgentKind::Codex => None,
        };
        let token = new_token().context("cannot make a token")?;

        let info = lock(&self.store).add_agent(&NewAgent {
            story_writer: plan.story_writer,
            project: place.project,
            task: place.task,
            role: plan.role,
            kind: plan.kind,
            model: &plan.model,
            session_id: session_id.as_deref(),
            name: place.name,
            worktree: place.worktree,
            branch: place.branch,
            ports: place.ports,
        })?;

        // Checked again under the lock that a stop takes after it sets its flag: a stop
        // either finds the new entry or this sees the flag.
        let mut live = lock(&self.live);
        let refusal = self
            .place_refusal(place)
            .or_else(|| {
                asker
                    .is_some_and(|asker| live.get(&asker).is_none_or(|agent| agent.stopped_by_user))
                    .then_some(STOPPED_BY_USER)
            })
            .map(str::to_owned)
            .or_else(|| limit_refusal(&live, place.task, &plan))
            .or_else(|| role_refusal(&live, place.project, plan.role).map(str::to_owned));
        if let Some(reason) = refusal {
            drop(live);
            if let Err(error) = lock(&self.store).delete_agent(info.id) {
                log::error!("cannot delete agent {}: {error}", info.id.0);
            }

            bail!(reason);
        }

        live.insert(
            info.id,
            Live {
                info: info.clone(),
                plan,
                token,
                merge: StatusMerge::default(),
                session_id,
                session_confirmed: false,
                screen: Some(ScreenText::default()),
                ready: None,
                delivery_open: true,
                stop_requested: false,
                stopped_by_user: false,
                typing: UserTyping::default(),
                rest: RestClock::default(),
                paste: Arc::default(),
            },
        );

        Ok(info)
    }

    /// Starts a `Resumable` agent again in its worktree with its saved session. The role
    /// prompt and the brief are not sent again: the session has them (ADR 0004). It counts
    /// against the agent limits. Returns the agent as it is when it already runs.
    pub(crate) fn resume(self: &Arc<Self>, id: AgentId) -> Result<AgentInfo> {
        if let Some(agent) = lock(&self.live).get(&id) {
            return running_agent(agent);
        }

        let stored = lock(&self.store)
            .agent(id)?
            .context("the agent does not exist")?;
        let mut info = stored.info;
        if info.lifecycle != AgentLifecycle::Resumable
            || !stored.session_confirmed
            || stored.session_id.is_none()
        {
            bail!("{} has no saved session, so it cannot resume", info.name);
        }

        if self
            .shutting_down
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            bail!("the daemon is stopping");
        }

        let mut plan = self
            .plan(info.kind, info.role)?
            .with_model(Some(info.model.clone()));
        if stored.story_writer {
            plan = plan.into_story_writer();
        }
        let (task_name, env) = self.resume_env(&info)?;
        let token = new_token().context("cannot make a token")?;

        info.lifecycle = AgentLifecycle::Starting;
        info.terminal = None;
        info.ended_at = None;

        {
            let mut live = lock(&self.live);
            if let Some(running) = live.get(&id) {
                return running_agent(running);
            }
            if let Some(reason) = role_refusal(&live, info.project, info.role) {
                bail!(reason);
            }

            let place = Place {
                project: info.project,
                task: info.task,
                name: &info.name,
                worktree: &info.worktree,
                branch: &info.branch,
                ports: &[],
            };
            let refusal = self
                .place_refusal(&place)
                .map(str::to_owned)
                .or_else(|| limit_refusal(&live, info.task, &plan));
            if let Some(reason) = refusal {
                bail!(reason);
            }

            let mut agent = Live {
                info: info.clone(),
                plan,
                token,
                merge: StatusMerge::default(),
                session_id: stored.session_id,
                session_confirmed: false,
                screen: Some(ScreenText::default()),
                ready: None,
                delivery_open: false,
                stop_requested: false,
                stopped_by_user: false,
                typing: UserTyping::default(),
                rest: RestClock::default(),
                paste: Arc::default(),
            };
            self.publish(&mut agent);
            live.insert(id, agent);
        }

        let start = Start {
            agent: id,
            task_name,
            env,
            first_message: None,
            after_first_message: None,
        };
        if let Err(error) = self.launch(start, true) {
            self.back_to_resumable(id);

            return Err(error);
        }

        Ok(self.info(id).unwrap_or(info))
    }

    /// The task's name and the ports environment the agent had before.
    fn resume_env(&self, info: &AgentInfo) -> Result<(String, Vec<(String, String)>)> {
        let Some(task) = info.task else {
            return Ok((String::new(), Vec::new()));
        };

        let store = lock(&self.store);
        let mut task = store.task(task)?.context("the task is gone")?;
        if info.role == AgentRole::Worker {
            task.ports = store.agent_ports(info.id)?;
        }

        Ok((task.name.clone(), task_env(&task)))
    }

    /// A resume that could not start the process leaves the agent as it was.
    fn back_to_resumable(&self, id: AgentId) {
        let Some(mut agent) = lock(&self.live).remove(&id) else {
            return;
        };

        agent.info.lifecycle = AgentLifecycle::Resumable;
        agent.info.terminal = None;
        agent.info.ended_at = Some(unix_millis());
        self.publish(&mut agent);
    }

    /// Resumes the receiver of a message when it is `Resumable`, before the message is
    /// queued. A refused resume is the error the sender sees.
    pub(crate) fn resume_for_message(self: &Arc<Self>, id: AgentId) -> Result<()> {
        let resumable = lock(&self.store)
            .agent(id)?
            .is_some_and(|stored| stored.info.lifecycle == AgentLifecycle::Resumable);

        if resumable {
            self.resume(id)?;
        }

        Ok(())
    }

    /// Resumes a `Resumable` agent that has unread messages, on a thread of its own.
    /// The normal delivery pastes them once the agent is idle.
    fn resume_for_messages(self: &Arc<Self>, id: AgentId) {
        let wanted = {
            let store = lock(&self.store);

            store.agent(id).and_then(|stored| {
                let resumable =
                    stored.is_some_and(|stored| stored.info.lifecycle == AgentLifecycle::Resumable);

                Ok(resumable && store.has_unread(id)?)
            })
        };
        match wanted {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                log::error!("cannot check agent {} for messages: {error}", id.0);

                return;
            }
        }

        let agents = Arc::clone(self);
        let spawned = thread::Builder::new()
            .name(format!("resume-{}", id.0))
            .spawn(move || {
                if let Err(error) = agents.resume(id) {
                    log::warn!("cannot resume agent {} for its messages: {error:#}", id.0);
                }
            });

        if let Err(error) = spawned {
            log::error!("cannot start the resume thread: {error}");
        }
    }

    /// Why nothing new may start in the place: its task closes or its project is removed.
    fn place_refusal(&self, place: &Place<'_>) -> Option<&'static str> {
        if self.is_closing(place.task) {
            Some("the task is closing")
        } else if self.is_removing(place.project) {
            Some("the project is being removed")
        } else {
            None
        }
    }

    /// True when the user stopped the agent, or its process ended since. A call from
    /// such an agent must not start anything new.
    pub(crate) fn is_stopped(&self, id: AgentId) -> bool {
        lock(&self.live)
            .get(&id)
            .is_none_or(|agent| agent.stopped_by_user)
    }

    /// Drops an agent that never ran, without telling anyone.
    pub(crate) fn forget(&self, id: AgentId) {
        lock(&self.live).remove(&id);
    }

    /// Tells every client about an agent that was just added.
    pub(crate) fn announce(&self, id: AgentId) {
        if let Some(info) = self.info(id) {
            self.clients.broadcast(&Event::AgentChanged { agent: info });
        }
    }

    pub(crate) fn info(&self, id: AgentId) -> Option<AgentInfo> {
        lock(&self.live).get(&id).map(|agent| agent.info.clone())
    }

    /// The live agent that the id and token name.
    pub(crate) fn authenticate(&self, id: AgentId, token: &str) -> Result<AgentInfo, Refused> {
        lock(&self.live)
            .get(&id)
            .filter(|agent| same_token(&agent.token, token))
            .map(|agent| agent.info.clone())
            .ok_or(Refused)
    }

    #[cfg(test)]
    pub(crate) fn token_for_test(&self, id: AgentId) -> Option<String> {
        lock(&self.live).get(&id).map(|agent| agent.token.clone())
    }

    /// Shows the agent as blocked with `text` until it works or the app types into it,
    /// and tells every client the user is needed.
    pub(crate) fn notify(&self, id: AgentId, text: &str) {
        self.update(id, |live| live.merge.notify(text));

        if let Some(info) = self.info(id) {
            self.send_notice(NoticeKind::NeedsDecision, &info, text.to_owned());
        }
    }

    /// The user typed or pasted into a terminal: a notice on the agent in it no longer
    /// applies, and the orchestrator hears when the user typed into a worker (ADR 0002).
    /// Resizes, focus and scrollback requests only show the terminal; they change nothing.
    ///
    /// Returns the agent whose unsent line this input sent. Call
    /// [`Self::deliver_unread`] for it once the input reached the terminal, so the
    /// messages come after the line.
    pub(crate) fn app_input(
        self: &Arc<Self>,
        terminal: TerminalId,
        input: &TerminalInput,
    ) -> Option<AgentId> {
        if !matches!(
            input,
            TerminalInput::Key(_) | TerminalInput::Text(_) | TerminalInput::Paste(_)
        ) {
            return None;
        }

        let (id, role) = lock(&self.live)
            .values()
            .find(|agent| agent.info.terminal == Some(terminal))
            .map(|agent| (agent.info.id, agent.info.role))?;

        self.update(id, |live| live.merge.app_input());

        let (told, sent) = {
            let mut live = lock(&self.live);
            let agent = live.get_mut(&id)?;
            let now = Instant::now();

            agent.rest.restart(now);

            let sent = agent.typing.track_draft(input, now);
            let told = role == AgentRole::Worker && agent.typing.observe(input, now);

            (told, sent)
        };
        if told {
            self.user_typed(id);
        }

        sent.then_some(id)
    }

    fn user_typed(self: &Arc<Self>, worker: AgentId) {
        let Some(info) = self.info(worker) else {
            return;
        };
        let Some(task) = info.task else {
            return;
        };

        let orchestrator = lock(&self.store).list_agents(task).map(|agents| {
            agents
                .into_iter()
                .find(|agent| agent.role == AgentRole::Orchestrator)
        });
        let orchestrator = match orchestrator {
            Ok(Some(orchestrator)) => orchestrator,
            Ok(None) => return,
            Err(error) => {
                log::error!("cannot find the orchestrator of task {}: {error}", task.0);

                return;
            }
        };

        let text = format!("The user typed into {}'s terminal.", info.name);
        let posted = self.messages.post(&NewMessage {
            project: info.project,
            task: Some(task),
            from: None,
            to: orchestrator.id,
            kind: MessageKind::UserInput,
            text: &text,
            delivered: false,
        });
        match posted {
            Ok(_) => self.deliver_unread(orchestrator.id),
            Err(error) => log::error!("cannot tell the orchestrator about the user: {error:#}"),
        }
    }

    /// Ends the agent's process for good (`swarm exit`): the lifecycle becomes
    /// `Stopped`, not `Resumable`.
    pub(crate) fn exit(&self, id: AgentId) {
        let terminal = {
            let mut live = lock(&self.live);
            let Some(agent) = live.get_mut(&id) else {
                return;
            };
            agent.stop_requested = true;

            agent.info.terminal
        };

        if let Some(hub) = terminal.and_then(|terminal| self.terminals.get(terminal))
            && !hub.send_input(TerminalInput::Kill)
        {
            log::debug!("agent {} already ended", id.0);
        }
    }

    /// Starts the agent's process in the task worktree.
    pub(crate) fn start(self: &Arc<Self>, start: Start) -> Result<()> {
        self.launch(start, false)
    }

    /// Starts the process of a new agent, or of one that continues its saved session.
    fn launch(self: &Arc<Self>, start: Start, resuming: bool) -> Result<()> {
        let id = start.agent;
        let known = self.info(id);
        if self.is_closing(known.as_ref().and_then(|info| info.task)) {
            bail!("the task is closing");
        }
        if known.is_some_and(|info| self.is_removing(info.project)) {
            bail!("the project is being removed");
        }

        let (plan, token, session_id) = {
            let live = lock(&self.live);
            let entry = live.get(&id).context("the agent is not registered")?;

            (
                entry.plan.clone(),
                entry.token.clone(),
                entry.session_id.clone(),
            )
        };

        let command = Self::find_command(&plan.command)?;

        let info = self.info(id).context("the agent is not registered")?;
        let project_root = lock(&self.store)
            .project(info.project)?
            .map(|project| project.path)
            .context("the project is gone")?;

        let file = if plan.story_writer {
            PromptFile::Story
        } else {
            PromptFile::for_role(plan.role)
        };
        let prompt = prompts::build(
            file,
            &Harness {
                story_writer: plan.story_writer,
                agent: id,
                task: info.task,
                task_name: &start.task_name,
                role: plan.role,
                kind: plan.kind,
                skip_permissions: plan.skip_permissions,
                socket: &self.config.socket,
            },
            self.config.settings.as_deref().and_then(Path::parent),
            &project_root,
        );

        let harness_env = harness_env(&info, &self.config.socket, &token);
        let writable_roots = Self::writable_roots(&plan, &info.worktree);

        let session = match (resuming, session_id.as_deref()) {
            (true, Some(session_id)) => Session::Resume(session_id),
            _ => Session::New(session_id.as_deref()),
        };

        let agent_dir = self.config.data_dir.join("agents").join(id.0.to_string());
        let launch = adapters::build(&LaunchSpec {
            kind: plan.kind,
            command: &command,
            model: &plan.model,
            prompt: &prompt,
            worktree: &info.worktree,
            skip_permissions: plan.skip_permissions,
            swarm: &self.config.swarm,
            agent_dir: &agent_dir,
            session,
            harness_env: &harness_env,
            writable_roots: &writable_roots,
            deny_subagents: plan.role != AgentRole::Worker,
        });
        write_files(&agent_dir, &launch.files)?;

        let mut env = start.env;
        env.retain(|(name, _)| harness_env.iter().all(|(own, _)| own != name));
        env.extend(harness_env);
        env.push(("PATH".to_owned(), self.agent_path()));

        // A resumed TUI takes no input at once either: delivery waits for it like a
        // first message does.
        let ready = (start.first_message.is_some() || resuming).then(flume::unbounded);
        if let Some((sender, _)) = &ready {
            self.update(id, |live| {
                live.ready = Some(sender.clone());
                live.delivery_open = false;

                false
            });
        }
        let ready = ready.map(|(_, receiver)| receiver);

        let (started, output, exited) = (Arc::clone(self), Arc::clone(self), Arc::clone(self));
        let extras = Extras {
            env,
            on_started: Some(Box::new(move |terminal| {
                started.update(id, |live| {
                    live.info.terminal = Some(terminal);
                    live.info.lifecycle = AgentLifecycle::Running;
                    live.info.ended_at = None;
                    live.info.started_at = Some(unix_millis());

                    true
                });
            })),
            on_exit: Some(Box::new(move |exit| exited.exited(id, exit.as_ref()))),
            on_output: Some(Box::new(move |program_output| {
                output.output(id, program_output);
            })),
            process: None,
        };
        let request = CreateTerminal {
            kind: TerminalKind::Agent,
            command: Some(launch.argv),
            cwd: Some(info.worktree.clone()),
            size: TERMINAL_SIZE,
            palette: TERMINAL_PALETTE,
            task: Some(terminal_key(&info)),
        };
        let hub = self
            .terminals
            .create_with(request, extras)
            .context("cannot start the agent")?;

        if self.ended_while_starting(id, info.task) {
            hub.send_input(TerminalInput::Kill);
        }

        match (start.first_message, ready) {
            (Some(message), Some(receiver)) => {
                self.type_when_ready(id, hub, message, receiver, start.after_first_message);
            }
            (None, Some(receiver)) => self.open_when_ready(id, receiver),
            _ => {}
        }

        Ok(())
    }

    /// Opens delivery for a resumed agent once it can take input, then pastes what is
    /// unread. Nothing is typed first: the session has its prompt.
    fn open_when_ready(self: &Arc<Self>, id: AgentId, ready: flume::Receiver<Ready>) {
        let agents = Arc::clone(self);
        let spawned = thread::Builder::new()
            .name(format!("resume-ready-{}", id.0))
            .spawn(move || {
                let waited = wait_until_ready(
                    &ready,
                    || agents.waiting(id),
                    FIRST_MESSAGE_PATIENCE,
                    SESSION_START_GRACE,
                );
                if !waited {
                    log::debug!("agent {} ended before it took input", id.0);

                    return;
                }

                agents.update(id, |live| {
                    live.delivery_open = true;

                    false
                });
                agents.deliver_unread(id);
            });

        if let Err(error) = spawned {
            log::error!("cannot start the resume thread: {error}");
        }
    }

    /// True when a stop, a close or `swarm exit` ran while the process started. Their
    /// kill found no terminal to send to: the hub is not known until the process runs.
    fn ended_while_starting(&self, id: AgentId, task: Option<TaskId>) -> bool {
        let closing = self.is_closing(task);

        let mut live = lock(&self.live);
        let Some(agent) = live.get_mut(&id) else {
            // A stop ended it as an agent that never started.
            return true;
        };

        if closing {
            agent.stop_requested = true;
        }

        agent.stopped_by_user || agent.stop_requested
    }

    /// `PATH` with the folder of the `swarm` binary first, so agents can run `swarm`. The
    /// folder of `gh` and Swarm's own bin folder come last.
    fn agent_path(&self) -> String {
        let mut folders: Vec<PathBuf> = self
            .config
            .swarm
            .parent()
            .map(Path::to_path_buf)
            .into_iter()
            .collect();
        folders.extend(
            std::env::var_os("PATH")
                .iter()
                .flat_map(std::env::split_paths),
        );

        let github = &self.config.github;
        let gh_folder = github
            .find()
            .and_then(|gh| gh.parent().map(Path::to_path_buf));
        for folder in gh_folder
            .into_iter()
            .chain([github.bin_dir().to_path_buf()])
        {
            if !folders.contains(&folder) {
                folders.push(folder);
            }
        }

        std::env::join_paths(folders).map_or_else(
            |_| std::env::var("PATH").unwrap_or_default(),
            |path| path.to_string_lossy().into_owned(),
        )
    }

    /// The git folders a Codex sandbox must write for `git commit` in a worktree.
    fn writable_roots(plan: &Plan, worktree: &Path) -> Vec<PathBuf> {
        if plan.kind != AgentKind::Codex || plan.skip_permissions {
            return Vec::new();
        }

        git::writable_git_dirs(worktree).unwrap_or_else(|error| {
            log::warn!(
                "cannot find the git folders of {}: {error}",
                worktree.display()
            );

            Vec::new()
        })
    }

    /// Ends an agent that never ran, or never will, and tells every client it broke
    /// unless it ended on purpose.
    pub(crate) fn fail(self: &Arc<Self>, id: AgentId, message: &str) {
        let Some(mut agent) = lock(&self.live).remove(&id) else {
            return;
        };

        self.messages.clear_queued(id);

        agent.merge.fail(message);
        agent.info.lifecycle = AgentLifecycle::Stopped;
        agent.info.ended_at = Some(unix_millis());
        self.publish(&mut agent);

        if !self.is_closing(agent.info.task) {
            self.tell_worker_stopped(&agent.info, &format!("failed: {message}"));
        }

        if !self.is_ending(&agent) {
            let text = format!("Failed to start: {message}");
            self.send_notice(NoticeKind::Broke, &agent.info, text);
        }

        self.follow_review(&agent);
    }

    /// The orchestrator hears that one of its workers failed to start or ended.
    fn tell_worker_stopped(self: &Arc<Self>, worker: &AgentInfo, what: &str) {
        let (AgentRole::Worker, Some(task)) = (worker.role, worker.task) else {
            return;
        };

        let orchestrator = lock(&self.store).list_agents(task).map(|agents| {
            agents
                .into_iter()
                .find(|agent| agent.role == AgentRole::Orchestrator)
        });
        let orchestrator = match orchestrator {
            Ok(Some(orchestrator)) => orchestrator,
            Ok(None) => return,
            Err(error) => {
                log::error!("cannot find the orchestrator of task {}: {error}", task.0);

                return;
            }
        };

        let text = format!("worker {} {what}", worker.name);
        let posted = self.messages.post(&NewMessage {
            project: worker.project,
            task: Some(task),
            from: None,
            to: orchestrator.id,
            kind: MessageKind::WorkerStopped,
            text: &text,
            delivered: false,
        });
        match posted {
            Ok(_) => self.deliver_unread(orchestrator.id),
            Err(error) => log::error!("cannot tell the orchestrator about a worker: {error:#}"),
        }
    }

    /// Applies a hook event from an agent that the socket has already identified.
    pub(crate) fn hook(self: &Arc<Self>, id: AgentId, event: &Value) {
        let mut live = lock(&self.live);
        let Some(agent) = live.get_mut(&id) else {
            return;
        };

        let outcome = agent.merge.hook(event);
        agent.screen = None;
        self.end_queue_if_stopped(agent);

        if let Some(session_id) = outcome.session_id {
            if agent.session_id.as_deref() != Some(session_id.as_str()) {
                if let Err(error) = lock(&self.store).set_agent_session(id, &session_id) {
                    log::error!("cannot save the session of agent {}: {error}", id.0);
                }
                agent.session_id = Some(session_id);
            }

            if !agent.session_confirmed {
                if let Err(error) = lock(&self.store).confirm_agent_session(id) {
                    log::error!("cannot confirm the session of agent {}: {error}", id.0);
                }
                agent.session_confirmed = true;
            }
        }
        if outcome.session_started {
            agent.signal_ready(Ready::SessionStart);
        }
        if outcome.changed {
            self.publish(agent);
        }
        agent.track_rest(Instant::now());
        self.send_notices(agent);
        drop(live);

        if outcome.stopped || outcome.changed {
            self.deliver_unread(id);
        }
    }

    /// What the agent is doing, for a first message that got no ready signal.
    fn waiting(&self, id: AgentId) -> Waiting {
        match lock(&self.live).get(&id).map(|agent| agent.merge.status()) {
            None => Waiting::Gone,
            Some(AgentStatus::Blocked(_)) => Waiting::Blocked,
            Some(_) => Waiting::Other,
        }
    }

    /// Types the message as a paste once the agent is ready: startup dialogs would eat
    /// it before. It is never dropped while the agent lives. `after` runs when the paste
    /// and Enter went in.
    fn type_when_ready(
        self: &Arc<Self>,
        id: AgentId,
        hub: Arc<Hub>,
        message: String,
        ready: flume::Receiver<Ready>,
        after: Option<AfterFirstMessage>,
    ) {
        let agents = Arc::clone(self);
        let spawned = thread::Builder::new()
            .name(format!("first-message-{}", id.0))
            .spawn(move || {
                let waited = wait_until_ready(
                    &ready,
                    || agents.waiting(id),
                    FIRST_MESSAGE_PATIENCE,
                    SESSION_START_GRACE,
                );
                if !waited {
                    log::debug!("agent {} ended before its first message", id.0);

                    return;
                }

                let typed = hub.send_input(TerminalInput::Paste(message));
                sleep_for(ENTER_DELAY);

                let entered = typed && hub.send_input(TerminalInput::Text("\r".to_owned()));
                if !entered {
                    log::warn!("agent {} ended before its first message", id.0);
                }

                agents.update(id, |live| {
                    live.delivery_open = true;

                    false
                });

                if entered && let Some(after) = after {
                    after();
                }
            });

        if let Err(error) = spawned {
            log::error!("cannot start the first message thread: {error}");
        }
    }

    fn output(self: &Arc<Self>, id: AgentId, output: &TerminalOutput) {
        self.update(id, |live| match output {
            TerminalOutput::ProgramStatus(report) => {
                let changed = live.merge.program_status(report);
                live.screen = None;
                if report.state == ProgramState::Idle {
                    live.signal_ready(Ready::Idle);
                }

                changed
            }
            TerminalOutput::Snapshot(_) | TerminalOutput::Update(_) => live.watch_screen(output),
            _ => false,
        });

        if matches!(
            output,
            TerminalOutput::ProgramStatus(report)
                if matches!(report.state, ProgramState::Idle | ProgramState::Working)
        ) {
            self.deliver_unread(id);
        }
    }

    /// Pastes the agent's unread messages into its terminal when it can take them (see
    /// [`Live::takes_messages`]). They count as delivered once the paste reached the
    /// terminal.
    pub(crate) fn deliver_unread(self: &Arc<Self>, id: AgentId) {
        let (terminal, paste) = {
            let mut live = lock(&self.live);
            let Some(agent) = live.get_mut(&id) else {
                drop(live);
                self.resume_for_messages(id);

                return;
            };

            if !agent.accepts_messages() || self.messages.is_waiting(id) {
                return;
            }

            if agent.typing.drafting(Instant::now()) {
                let retry = agent.typing.begin_retry();
                drop(live);

                if retry {
                    self.retry_after_draft(id);
                }

                return;
            }

            (agent.info.terminal, Arc::clone(&agent.paste))
        };
        let Some(hub) = terminal.and_then(|terminal| self.terminals.get(terminal)) else {
            return;
        };

        let claim = match self.messages.claim(id) {
            Ok(claim) if !claim.is_empty() => claim,
            Ok(_) => return,
            Err(error) => {
                log::error!("cannot take the messages of agent {}: {error:#}", id.0);

                return;
            }
        };

        let agents = Arc::clone(self);
        let spawned = thread::Builder::new()
            .name(format!("deliver-{}", id.0))
            .spawn(move || {
                let _one_paste = lock(&paste);

                // Waiting for the paste lock took time: the agent may be blocked by now, the
                // user may have begun a line, or a `wait` may take the messages.
                if !agents.begin_paste(id) {
                    claim.release();
                    // A line the user began meanwhile needs its retry timer.
                    agents.deliver_unread(id);

                    return;
                }

                let typed = hub.send_input(TerminalInput::Paste(render_inbox(claim.messages())));
                sleep_for(ENTER_DELAY);

                // A prompt that opened since the paste would take this Enter as its answer.
                // The text stays in the input box: keep the claim and press Enter once the
                // prompt is gone, so the messages are not pasted a second time.
                if typed && !wait_out_block(|| agents.waiting(id), BLOCKED_POLL) {
                    log::warn!("agent {} ended before its messages were sent", id.0);
                    claim.release();

                    return;
                }

                if !typed || !hub.send_input(TerminalInput::Text("\r".to_owned())) {
                    log::warn!("agent {} ended before its messages arrived", id.0);
                }
                if typed {
                    claim.commit();
                }
            });

        if let Err(error) = spawned {
            log::error!("cannot start the delivery thread: {error}");
        }
    }

    /// Run with the paste lock held. False when the agent no longer takes messages or
    /// sits in a `wait`. A paste into a working agent lands in its input queue; the
    /// agent's next `wait` then ends at once (see [`Messages::begin_paste`]).
    fn begin_paste(&self, id: AgentId) -> bool {
        let live = lock(&self.live);
        let Some(agent) = live.get(&id) else {
            return false;
        };

        if !agent.takes_messages(Instant::now()) {
            return false;
        }

        let working = agent.merge.status() == AgentStatus::Working;

        self.messages.begin_paste(id, working)
    }

    /// Delivers again once the user's line no longer holds messages back. One thread
    /// per agent: later calls while it runs do nothing.
    fn retry_after_draft(self: &Arc<Self>, id: AgentId) {
        let agents = Arc::clone(self);
        let spawned = thread::Builder::new()
            .name(format!("draft-{}", id.0))
            .spawn(move || {
                while let Some(left) = agents.draft_remaining(id) {
                    sleep_for(left);
                }

                agents.deliver_unread(id);
            });

        if let Err(error) = spawned {
            log::error!("cannot start the draft thread: {error}");
            self.update(id, |live| {
                live.typing.retry_pending = false;

                false
            });
        }
    }

    /// How long the agent's draft still holds messages back. When there is none, the
    /// retry thread is done.
    fn draft_remaining(&self, id: AgentId) -> Option<Duration> {
        let mut live = lock(&self.live);
        let agent = live.get_mut(&id)?;

        let left = agent.typing.draft_remaining(Instant::now());
        if left.is_none() {
            agent.typing.retry_pending = false;
        }

        left
    }

    /// The paste queue of an agent that reads its input again is empty.
    fn end_queue_if_stopped(&self, agent: &Live) {
        if matches!(agent.merge.status(), AgentStatus::Idle | AgentStatus::Done) {
            self.messages.clear_queued(agent.info.id);
        }
    }

    fn exited(self: &Arc<Self>, id: AgentId, exit: Option<&ExitStatus>) {
        let Some(mut agent) = lock(&self.live).remove(&id) else {
            return;
        };

        self.messages.clear_queued(id);

        let failure_told = agent.merge.failure_told();
        if self.is_ending(&agent) {
            agent.merge.process_stopped();
        } else {
            agent.merge.process_exited(exit);
        }
        agent.info.terminal = None;
        agent.info.lifecycle = agent.ended_lifecycle();
        agent.info.ended_at = Some(unix_millis());
        self.publish(&mut agent);

        if !agent.stopped_by_user && !self.is_closing(agent.info.task) {
            let how = exit.map_or_else(|| "no exit status".to_owned(), exit_text);
            self.tell_worker_stopped(&agent.info, &format!("stopped, {how}"));
        }

        if let Some(reason) = exit_failure(exit)
            && !failure_told
            && !self.is_ending(&agent)
        {
            self.send_notice(NoticeKind::Broke, &agent.info, reason);
        }

        self.follow_review(&agent);

        for observer in lock(&self.on_end).iter() {
            observer(id, agent.stopped_by_user);
        }

        // Mail that came in while it stopped must not wait for the next message. Not
        // after a crash: a CLI that crashes right after each resume would loop.
        let crashed = !agent.stopped_by_user && exit_failure(exit).is_some();
        if agent.info.lifecycle == AgentLifecycle::Resumable && !crashed {
            self.resume_for_messages(id);
        }
    }

    /// Runs `change` on a live agent and publishes when it returns true.
    fn update(&self, id: AgentId, change: impl FnOnce(&mut Live) -> bool) {
        let mut live = lock(&self.live);
        let Some(agent) = live.get_mut(&id) else {
            return;
        };

        if change(agent) {
            self.publish(agent);
        }

        agent.track_rest(Instant::now());
        self.send_notices(agent);
        self.end_queue_if_stopped(agent);
    }

    fn publish(&self, agent: &mut Live) {
        agent.info.revision += 1;
        agent.info.status = agent.merge.status();
        agent.info.message = agent.merge.message().map(str::to_owned);

        if let Err(error) = lock(&self.store).save_agent(&agent.info) {
            log::error!("cannot save agent {}: {error}", agent.info.id.0);
        }

        self.clients.broadcast(&Event::AgentChanged {
            agent: agent.info.clone(),
        });
    }

    /// Tells every client what a change of the agent means for the user. Call it after
    /// every change, published or not: a notice hides a status change from the app.
    fn send_notices(&self, agent: &mut Live) {
        if let Some(text) = agent.merge.take_prompt() {
            self.send_notice(NoticeKind::Prompt, &agent.info, text);
        }

        if let Some(reason) = agent.merge.take_failure()
            && !self.is_ending(agent)
        {
            self.send_notice(NoticeKind::Broke, &agent.info, reason);
        }

        self.follow_review(agent);
    }

    /// Follows the swarm of the agent's task, to tell when it is ready for review.
    fn follow_review(&self, agent: &Live) {
        let Some(task) = agent.info.task else {
            return;
        };

        match agent.info.role {
            AgentRole::Worker if agent.merge.status() == AgentStatus::Working => {
                lock(&self.reviews)
                    .entry(task)
                    .or_default()
                    .worker_worked(agent.info.story_writer);
            }
            AgentRole::Worker if !self.is_halted(agent) => self.send_review_if_ready(task),
            AgentRole::Orchestrator => self.check_review(agent, task),
            AgentRole::Worker | AgentRole::StartOrchestrator | AgentRole::Grill => {}
        }
    }

    /// Follows the orchestrator of the task.
    fn check_review(&self, orchestrator: &Live, task: TaskId) {
        if self.is_ending(orchestrator) {
            return;
        }

        let rests = orchestrator.merge.is_resting()
            && orchestrator.info.lifecycle == AgentLifecycle::Running;

        lock(&self.reviews)
            .entry(task)
            .or_default()
            .orchestrator_changed(rests, orchestrator.merge.has_notice());

        self.send_review_if_ready(task);
    }

    /// Sends "ready for review" when the orchestrator rests and every worker is done,
    /// once per round of work. A task without workers is ready when its orchestrator
    /// rests; the hook then checks for new commits. It happens when the last of the two
    /// happens, so a worker that finishes after the orchestrator rested counts too.
    fn send_review_if_ready(&self, task: TaskId) {
        let now = Instant::now();
        let mut reviews = lock(&self.reviews);
        let Some(watch) = reviews
            .get_mut(&task)
            .filter(|watch| watch.may_be_ready(now))
        else {
            return;
        };

        let overdue = watch.overdue(now);
        let Some((orchestrator, name, swarm)) = self.orchestrator_when_work_is_done(task, overdue)
        else {
            return;
        };

        watch.swarm = swarm;

        if overdue {
            watch.time_out();
        }
        watch.sent = true;
        watch.claim += 1;
        let claim = watch.claim;
        drop(reviews);

        let ready = ReviewReady {
            task,
            orchestrator,
            name,
            claim,
            swarm,
            head: None,
        };
        let Some(hook) = lock(&self.on_ready).clone() else {
            self.send_ready_notice(&ready);

            return;
        };

        let for_hook = ready.clone();
        let spawned = thread::Builder::new()
            .name("review-ready".into())
            .spawn(move || hook(for_hook));
        if let Err(error) = spawned {
            log::error!("cannot start the review check of task {}: {error}", task.0);
            self.send_ready_notice(&ready);
        }
    }

    /// Sets what happens when a task is ready for review.
    pub(crate) fn on_ready(&self, hook: ReadyHook) {
        *lock(&self.on_ready) = Some(hook);
    }

    /// Sends the notice when the claim is still the current one: no worker worked and the
    /// orchestrator still rests.
    pub(crate) fn announce_ready(&self, ready: &ReviewReady) {
        let current = lock(&self.reviews)
            .get_mut(&ready.task)
            .filter(|watch| watch.holds(ready.claim))
            .map(|watch| watch.deadline = None)
            .is_some();

        if current {
            self.send_ready_notice(ready);
        }
    }

    /// Holds the notice back until the review story of `fingerprint` was written. False
    /// when the claim is stale.
    pub(crate) fn hold_review(self: &Arc<Self>, ready: &ReviewReady, fingerprint: u64) -> bool {
        let deadline = Instant::now() + *lock(&self.story_wait);
        let held = lock(&self.reviews)
            .get_mut(&ready.task)
            .is_some_and(|watch| watch.hold(ready.claim, fingerprint, deadline));

        if held {
            self.expire_hold_later(ready.task, ready.claim, fingerprint, deadline);
        }

        held
    }

    /// After the deadline, looks every minute for a chance to send the notice while the
    /// claim is current and the notice is not out, so a story writer that hangs or never
    /// posts cannot block "ready for review" for good, and a busy orchestrator only
    /// delays it.
    fn expire_hold_later(
        self: &Arc<Self>,
        task: TaskId,
        claim: u64,
        fingerprint: u64,
        deadline: Instant,
    ) {
        let agents = Arc::downgrade(self);
        let recheck = STORY_RECHECK.min(*lock(&self.story_wait));

        let spawned = thread::Builder::new()
            .name("story-wait".into())
            .spawn(move || {
                sleep_for(deadline.saturating_duration_since(Instant::now()));

                while let Some(agents) = agents.upgrade() {
                    let due = lock(&agents.reviews)
                        .get(&task)
                        .is_some_and(|watch| watch.waits_for(claim, fingerprint));
                    if !due {
                        return;
                    }

                    agents.send_review_if_ready(task);
                    drop(agents);

                    sleep_for(recheck);
                }
            });
        if let Err(error) = spawned {
            log::error!("cannot time the story wait: {error}");
        }
    }

    /// Records that the story was asked for `fingerprint`, so the next "ready for
    /// review" does not ask again. False, and nothing recorded, when that fingerprint was
    /// asked for already or a "ready for review" waits for a story.
    pub(crate) fn mark_story_asked(&self, task: TaskId, fingerprint: u64) -> bool {
        let mut reviews = lock(&self.reviews);
        let watch = reviews.entry(task).or_default();

        match watch.story {
            StoryHold::Waiting(_) => return false,
            StoryHold::Asked(asked) if asked == fingerprint => return false,
            StoryHold::Asked(_) | StoryHold::NotAsked => {}
        }

        watch.story = StoryHold::Asked(fingerprint);
        watch.deadline = None;

        true
    }

    /// Undoes [`Self::mark_story_asked`] when the ask could not be sent.
    pub(crate) fn forget_story_ask(&self, task: TaskId, fingerprint: u64) {
        if let Some(watch) = lock(&self.reviews).get_mut(&task)
            && watch.story == StoryHold::Asked(fingerprint)
        {
            watch.story = StoryHold::NotAsked;
        }
    }

    /// Takes the hold back, so the notice goes out now and not a second time later.
    pub(crate) fn release_hold(&self, ready: &ReviewReady, fingerprint: u64) {
        let mut reviews = lock(&self.reviews);
        let Some(watch) = reviews.get_mut(&ready.task) else {
            return;
        };

        if watch.claim == ready.claim && watch.story == StoryHold::Waiting(fingerprint) {
            watch.sent = true;
            watch.story = StoryHold::Asked(fingerprint);
            watch.deadline = None;
        }
    }

    /// The fingerprint the task's story was last asked for.
    pub(crate) fn story_asked(&self, task: TaskId) -> Option<u64> {
        match lock(&self.reviews).get(&task)?.story {
            StoryHold::Waiting(fingerprint) | StoryHold::Asked(fingerprint) => Some(fingerprint),
            StoryHold::NotAsked => None,
        }
    }

    /// The head of the Merged diff the last notice of the task was for.
    pub(crate) fn notified_head(&self, task: TaskId) -> Option<String> {
        lock(&self.reviews).get(&task)?.head.clone()
    }

    /// Sends the notice without a check.
    pub(crate) fn send_ready_notice(&self, ready: &ReviewReady) {
        if let Some(head) = &ready.head
            && let Some(watch) = lock(&self.reviews).get_mut(&ready.task)
        {
            watch.head = Some(head.clone());
        }

        self.send_notice(
            NoticeKind::ReadyForReview,
            &ready.orchestrator,
            ready.name.clone(),
        );
    }

    /// The running orchestrator, the task's name and whether the task has workers, when
    /// no worker is busy.
    fn orchestrator_when_work_is_done(
        &self,
        task: TaskId,
        ignore_writers: bool,
    ) -> Option<(AgentInfo, String, Swarm)> {
        let store = lock(&self.store);
        let found = store
            .list_agents(task)
            .and_then(|agents| Ok((agents, store.task(task)?)));

        match found {
            Ok((agents, Some(task))) if workers_done(&agents, ignore_writers) => {
                let swarm = if workerless(&agents) {
                    Swarm::Workerless
                } else {
                    Swarm::WithWorkers
                };

                agents
                    .into_iter()
                    .find(|agent| {
                        agent.role == AgentRole::Orchestrator
                            && agent.lifecycle == AgentLifecycle::Running
                    })
                    .map(|orchestrator| (orchestrator, task.name, swarm))
            }
            Ok(_) => None,
            Err(error) => {
                log::error!("cannot check whether task {} is ready: {error}", task.0);

                None
            }
        }
    }

    /// The agent ends on purpose or with the daemon, so a signal or a failure is no news.
    fn is_ending(&self, agent: &Live) -> bool {
        agent.stop_requested || self.is_halted(agent)
    }

    /// The user, a close or the daemon stops the agent, not the agent itself.
    fn is_halted(&self, agent: &Live) -> bool {
        agent.stopped_by_user
            || self
                .shutting_down
                .load(std::sync::atomic::Ordering::Relaxed)
            || self.is_closing(agent.info.task)
    }

    fn send_notice(&self, kind: NoticeKind, agent: &AgentInfo, text: String) {
        self.clients.broadcast(&Event::Notice {
            notice: Notice {
                kind,
                project: agent.project,
                task: agent.task,
                agent: agent.id,
                text,
                at: unix_millis(),
            },
        });
    }
}

/// The agent as it runs, or a refusal when it is on its way out.
fn running_agent(agent: &Live) -> Result<AgentInfo> {
    if agent.stopped_by_user || agent.stop_requested {
        bail!("the agent is stopping");
    }

    Ok(agent.info.clone())
}

/// Why the project may not run one more agent of `role`: the Start orchestrator and the
/// grill agent each run at most once per project, and never together.
fn role_refusal(
    live: &HashMap<AgentId, Live>,
    project: ProjectId,
    role: AgentRole,
) -> Option<&'static str> {
    let runs = |other| {
        live.values()
            .any(|agent| agent.info.project == project && agent.info.role == other)
    };

    match role {
        AgentRole::Grill if runs(AgentRole::StartOrchestrator) => {
            Some("the Start orchestrator already runs")
        }
        AgentRole::Grill if runs(AgentRole::Grill) => Some("a grill agent already runs"),
        AgentRole::StartOrchestrator if runs(AgentRole::Grill) => {
            Some("a grill agent runs: wait for it to end or stop it")
        }
        AgentRole::StartOrchestrator if runs(AgentRole::StartOrchestrator) => {
            Some("the Start orchestrator already runs")
        }
        _ => None,
    }
}

/// Why one more agent may not start: the task, or all tasks together, already have as
/// many agents starting or running as the settings allow. The Start orchestrator has no
/// task, so only the total counts for it.
fn limit_refusal(
    live: &HashMap<AgentId, Live>,
    task: Option<TaskId>,
    plan: &Plan,
) -> Option<String> {
    let running: Vec<&Live> = live
        .values()
        .filter(|agent| {
            matches!(
                agent.info.lifecycle,
                AgentLifecycle::Starting | AgentLifecycle::Running
            )
        })
        .collect();

    if let Some(task) = task {
        let in_task = running
            .iter()
            .filter(|agent| agent.info.task == Some(task))
            .count();
        if in_task >= plan.max_agents_per_task as usize {
            return Some(format!(
                "the task has {in_task} agents running, the limit is {} (Settings › Agents)",
                plan.max_agents_per_task
            ));
        }
    }

    if running.len() >= plan.max_agents_total as usize {
        return Some(format!(
            "{} agents are running, the limit is {} (Settings › Agents)",
            running.len(),
            plan.max_agents_total
        ));
    }

    None
}

/// Waits for the agent's ready signal. Returns false when the agent ended first.
/// Every `patience` without a signal, a blocked agent (for example on a trust dialog)
/// keeps the message waiting, and any other agent gets it anyway.
fn wait_until_ready(
    ready: &flume::Receiver<Ready>,
    waiting: impl Fn() -> Waiting,
    patience: Duration,
    grace: Duration,
) -> bool {
    loop {
        match ready.recv_timeout(patience) {
            Ok(Ready::Idle) => return true,
            Ok(Ready::SessionStart) => return wait_for_idle_report(ready, grace),
            Err(flume::RecvTimeoutError::Timeout) => match waiting() {
                Waiting::Gone => return false,
                Waiting::Blocked => {}
                Waiting::Other => return true,
            },
            Err(flume::RecvTimeoutError::Disconnected) => return false,
        }
    }
}

/// Waits while the agent is blocked, looking every `poll`. Returns false when the agent
/// ended first. There is no time limit: a permission prompt can wait for the user.
fn wait_out_block(waiting: impl Fn() -> Waiting, poll: Duration) -> bool {
    loop {
        match waiting() {
            Waiting::Gone => return false,
            Waiting::Blocked => sleep_for(poll),
            Waiting::Other => return true,
        }
    }
}

/// After `SessionStart`: an OSC 7501 report within `grace` wins, else go ahead.
fn wait_for_idle_report(ready: &flume::Receiver<Ready>, grace: Duration) -> bool {
    let deadline = Instant::now() + grace;

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());

        match ready.recv_timeout(remaining) {
            Ok(Ready::Idle) | Err(flume::RecvTimeoutError::Timeout) => return true,
            Ok(Ready::SessionStart) => {}
            Err(flume::RecvTimeoutError::Disconnected) => return false,
        }
    }
}

/// `park_timeout` can wake early, so wait until the whole time has passed.
fn sleep_for(duration: Duration) {
    let deadline = Instant::now() + duration;

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return;
        }

        thread::park_timeout(remaining);
    }
}

/// The folder is private (0700) and so are its files (0600): they hold the prompt.
fn write_files(folder: &Path, files: &[adapters::LaunchFile]) -> Result<()> {
    std::fs::create_dir_all(folder)
        .with_context(|| format!("cannot create {}", folder.display()))?;
    std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700))
        .with_context(|| format!("cannot protect {}", folder.display()))?;

    for file in files {
        let write = || -> std::io::Result<()> {
            let mut opened = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&file.path)?;
            opened.write_all(file.contents.as_bytes())?;

            std::fs::set_permissions(&file.path, std::fs::Permissions::from_mode(0o600))
        };

        write().with_context(|| format!("cannot write {}", file.path.display()))?;
    }

    Ok(())
}

/// The words for a role in `SWARM_ROLE`.
pub(crate) fn role_name(role: AgentRole) -> &'static str {
    match role {
        AgentRole::Orchestrator => "orchestrator",
        AgentRole::Worker => "worker",
        AgentRole::StartOrchestrator => "start_orchestrator",
        AgentRole::Grill => "grill",
    }
}

/// The `SWARM_*` variables of an agent.
fn harness_env(info: &AgentInfo, socket: &Path, token: &str) -> Vec<(String, String)> {
    let mut env = vec![
        (
            "SWARM_SOCKET".to_owned(),
            socket.to_string_lossy().into_owned(),
        ),
        ("SWARM_AGENT_ID".to_owned(), info.id.0.to_string()),
        ("SWARM_AGENT_NAME".to_owned(), info.name.clone()),
    ];
    if let Some(task) = info.task {
        env.push(("SWARM_TASK".to_owned(), task.0.to_string()));
    }
    env.push(("SWARM_TOKEN".to_owned(), token.to_owned()));
    env.push(("SWARM_ROLE".to_owned(), role_name(info.role).to_owned()));

    env
}

/// Compares without stopping at the first difference.
fn same_token(expected: &str, given: &str) -> bool {
    expected.len() == given.len()
        && expected
            .bytes()
            .zip(given.bytes())
            .fold(0, |difference, (left, right)| difference | (left ^ right))
            == 0
}

/// The text of the screen, row by row.
#[derive(Default)]
struct ScreenText {
    rows: BTreeMap<u16, String>,
}

impl ScreenText {
    fn apply(&mut self, output: &TerminalOutput) {
        match output {
            TerminalOutput::Snapshot(snapshot) => {
                self.rows = snapshot
                    .rows
                    .iter()
                    .enumerate()
                    .map(|(index, row)| (u16::try_from(index).unwrap_or(u16::MAX), row_text(row)))
                    .collect();
            }
            TerminalOutput::Update(update) => {
                for (index, row) in &update.rows {
                    self.rows.insert(*index, row_text(row));
                }
            }
            _ => {}
        }
    }

    fn text(&self) -> String {
        self.rows
            .values()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// The key the app finds an agent's task by: the task, the project's grill agent or
/// the project's Start tab.
pub(crate) fn terminal_key(info: &AgentInfo) -> String {
    match (info.task, info.role) {
        (Some(task), _) => task.terminal_key(),
        (None, AgentRole::Grill) => grill_key(info.project),
        (None, _) => start_key(info.project),
    }
}

pub(crate) fn grill_key(project: ProjectId) -> String {
    format!("project:{}/grill", project.0)
}

/// Keeps in step with `start_key` in the app's model.
pub(crate) fn start_key(project: ProjectId) -> String {
    format!("project:{}/start", project.0)
}

pub(crate) fn row_text(row: &Row) -> String {
    let mut line = String::new();
    for span in &row.texts {
        while line.chars().count() < usize::from(span.col) {
            line.push(' ');
        }
        line.push_str(&span.text);
    }

    line
}

#[cfg(test)]
mod tests {
    use swarm_protocol::read;
    use swarm_term::ProgramStatus;

    use crate::hub::{ClientSink, Frame};

    use super::*;

    const SHORT: Duration = Duration::from_millis(40);

    fn test_plan(kind: AgentKind, role: AgentRole) -> Plan {
        Plan {
            kind,
            role,
            model: "model".to_owned(),
            command: "agent".to_owned(),
            skip_permissions: false,
            max_agents_per_task: 6,
            max_agents_total: 16,
            story_writer: false,
        }
    }

    fn channel() -> (flume::Sender<Ready>, flume::Receiver<Ready>) {
        flume::unbounded()
    }

    #[test]
    fn an_idle_report_is_ready() {
        let (sender, receiver) = channel();
        sender.send(Ready::Idle).expect("send");

        assert!(wait_until_ready(&receiver, || Waiting::Other, SHORT, SHORT));
    }

    #[test]
    fn session_start_alone_is_ready_after_the_grace_time() {
        let (sender, receiver) = channel();
        sender.send(Ready::SessionStart).expect("send");
        let start = Instant::now();

        let ready = wait_until_ready(&receiver, || Waiting::Other, SHORT, SHORT * 3);

        assert!(ready);
        assert!(start.elapsed() >= SHORT * 3);
    }

    #[test]
    fn an_idle_report_after_session_start_does_not_wait_for_the_grace_time() {
        let (sender, receiver) = channel();
        sender.send(Ready::SessionStart).expect("send");
        sender.send(Ready::Idle).expect("send");
        let start = Instant::now();

        assert!(wait_until_ready(
            &receiver,
            || Waiting::Other,
            SHORT,
            Duration::from_secs(5)
        ));
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn a_blocked_agent_keeps_the_message_waiting() {
        let (sender, receiver) = channel();
        let polls = std::sync::atomic::AtomicU32::new(0);

        let ready = wait_until_ready(
            &receiver,
            || {
                if polls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 3 {
                    Waiting::Blocked
                } else {
                    sender.send(Ready::Idle).ok();
                    Waiting::Blocked
                }
            },
            SHORT,
            SHORT,
        );

        assert!(ready);
        assert!(polls.load(std::sync::atomic::Ordering::Relaxed) >= 4);
    }

    #[test]
    fn an_agent_that_is_not_blocked_gets_the_message_anyway() {
        let (_sender, receiver) = channel();

        assert!(wait_until_ready(&receiver, || Waiting::Other, SHORT, SHORT));
    }

    #[test]
    fn an_agent_that_exited_drops_the_message() {
        let (_sender, receiver) = channel();
        assert!(!wait_until_ready(&receiver, || Waiting::Gone, SHORT, SHORT));

        let (sender, receiver) = channel();
        drop(sender);
        assert!(!wait_until_ready(
            &receiver,
            || Waiting::Other,
            SHORT,
            SHORT
        ));
    }

    fn live(kind: AgentKind, state: ProgramState) -> Live {
        let mut merge = StatusMerge::default();
        merge.program_status(&ProgramStatus {
            state,
            message: None,
        });

        Live {
            info: AgentInfo {
                id: AgentId(1),
                project: ProjectId(1),
                task: Some(TaskId(1)),
                role: AgentRole::Orchestrator,
                kind,
                model: "model".to_owned(),
                name: "orchestrator".to_owned(),
                worktree: PathBuf::from("/repo"),
                branch: "main".to_owned(),
                terminal: Some(TerminalId(1)),
                status: AgentStatus::Unknown,
                message: None,
                lifecycle: AgentLifecycle::Running,
                revision: 0,
                created_at: 0,
                started_at: None,
                ended_at: None,
                story_writer: false,
            },
            plan: test_plan(kind, AgentRole::Orchestrator),
            token: String::new(),
            merge,
            session_id: None,
            session_confirmed: false,
            screen: None,
            ready: None,
            delivery_open: true,
            stop_requested: false,
            stopped_by_user: false,
            typing: UserTyping::default(),
            rest: RestClock::default(),
            paste: Arc::default(),
        }
    }

    #[test]
    fn claude_code_takes_messages_while_idle_done_or_working() {
        for state in [
            ProgramState::Idle,
            ProgramState::Done,
            ProgramState::Working,
        ] {
            assert!(
                live(AgentKind::ClaudeCode, state).takes_messages(Instant::now()),
                "{state:?}"
            );
        }
    }

    #[test]
    fn codex_takes_messages_only_while_idle_or_done() {
        let now = Instant::now();

        assert!(live(AgentKind::Codex, ProgramState::Idle).takes_messages(now));
        assert!(live(AgentKind::Codex, ProgramState::Done).takes_messages(now));
        assert!(!live(AgentKind::Codex, ProgramState::Working).takes_messages(now));
    }

    #[test]
    fn no_agent_takes_messages_while_blocked_in_error_or_unknown() {
        let blocked = [
            ProgramState::Blocked(swarm_term::BlockedKind::Permission),
            ProgramState::Blocked(swarm_term::BlockedKind::Question),
            ProgramState::Blocked(swarm_term::BlockedKind::Auth),
            ProgramState::Blocked(swarm_term::BlockedKind::Other),
            ProgramState::Error,
            ProgramState::Clear,
        ];

        for kind in [AgentKind::ClaudeCode, AgentKind::Codex] {
            for state in blocked {
                assert!(
                    !live(kind, state).takes_messages(Instant::now()),
                    "{kind:?} {state:?}"
                );
            }

            let mut silent = live(kind, ProgramState::Idle);
            silent.merge = StatusMerge::default();
            assert!(
                !silent.takes_messages(Instant::now()),
                "{kind:?} before any report"
            );
        }
    }

    #[test]
    fn nothing_is_typed_before_the_first_message_went_in() {
        let mut agent = live(AgentKind::ClaudeCode, ProgramState::Idle);
        agent.delivery_open = false;

        assert!(!agent.takes_messages(Instant::now()));
    }

    #[test]
    fn a_notice_blocks_delivery_until_the_agent_works_again() {
        let mut agent = live(AgentKind::ClaudeCode, ProgramState::Working);
        agent.merge.notify("look here");
        assert!(!agent.takes_messages(Instant::now()));

        agent.merge.program_status(&ProgramStatus {
            state: ProgramState::Working,
            message: None,
        });
        assert!(agent.takes_messages(Instant::now()));
    }

    #[test]
    fn sleep_for_waits_the_whole_time() {
        let start = Instant::now();

        sleep_for(SHORT);

        assert!(start.elapsed() >= SHORT);
    }

    #[test]
    fn agent_files_are_private() {
        let folder = PathBuf::from(format!("/tmp/swd-unit-{}", std::process::id()));
        let file = adapters::LaunchFile {
            path: folder.join("prompt.md"),
            contents: "secret".to_owned(),
        };
        std::fs::create_dir_all(&folder).expect("folder");
        std::fs::write(&file.path, "old").expect("old file");

        write_files(&folder, std::slice::from_ref(&file)).expect("write");

        let mode = |path: &Path| {
            std::fs::metadata(path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode(&folder), 0o700);
        assert_eq!(mode(&file.path), 0o600);
        assert_eq!(std::fs::read_to_string(&file.path).expect("read"), "secret");
        std::fs::remove_dir_all(&folder).expect("cleanup");
    }

    fn typed(text: &str) -> TerminalInput {
        TerminalInput::Text(text.to_owned())
    }

    fn key(name: &str, text: Option<&str>) -> TerminalInput {
        TerminalInput::Key(swarm_term::Key {
            name: name.to_owned(),
            modifiers: swarm_term::Modifiers::default(),
            text: text.map(str::to_owned),
            repeat: false,
        })
    }

    #[test]
    fn the_first_enter_after_typing_tells_the_orchestrator() {
        let mut typing = UserTyping::default();
        let now = Instant::now();

        assert!(!typing.observe(&key("a", Some("a")), now));
        assert!(!typing.observe(&typed("bc"), now));
        assert!(typing.observe(&key("enter", None), now));
    }

    #[test]
    fn an_enter_without_typing_is_not_news() {
        let mut typing = UserTyping::default();

        assert!(!typing.observe(&key("enter", None), Instant::now()));
        assert!(!typing.observe(&typed("\r"), Instant::now()));
    }

    #[test]
    fn text_or_a_paste_that_ends_in_a_line_break_counts_as_typing_and_enter() {
        let now = Instant::now();

        assert!(UserTyping::default().observe(&typed("ls\r"), now));
        assert!(UserTyping::default().observe(&TerminalInput::Paste("a\nb\n".to_owned()), now));
        assert!(!UserTyping::default().observe(&TerminalInput::Paste("no break".to_owned()), now));
    }

    #[test]
    fn keys_that_type_nothing_do_not_count() {
        let mut typing = UserTyping::default();
        let now = Instant::now();

        assert!(!typing.observe(&key("up", None), now));
        assert!(!typing.observe(&TerminalInput::Focus(true), now));
        assert!(!typing.observe(&key("enter", None), now));
    }

    #[test]
    fn the_orchestrator_hears_at_most_once_in_thirty_seconds() {
        let mut typing = UserTyping::default();
        let start = Instant::now();

        assert!(typing.observe(&typed("a\r"), start));
        assert!(!typing.observe(&typed("b\r"), start + Duration::from_secs(29)));
        assert!(typing.observe(&typed("c\r"), start + Duration::from_secs(30)));
    }

    #[test]
    fn typing_starts_a_draft_and_enter_ends_it() {
        let mut typing = UserTyping::default();
        let now = Instant::now();

        assert!(!typing.track_draft(&key("a", Some("a")), now));
        assert!(typing.drafting(now));

        assert!(typing.track_draft(&key("enter", None), now));
        assert!(!typing.drafting(now));
    }

    #[test]
    fn an_enter_without_a_draft_sends_nothing() {
        let mut typing = UserTyping::default();

        assert!(!typing.track_draft(&key("enter", None), Instant::now()));
        assert!(!typing.track_draft(&typed("\r"), Instant::now()));
    }

    #[test]
    fn a_line_break_in_text_ends_the_draft_unless_more_text_follows() {
        let now = Instant::now();

        for (text, ends) in [("ls\r", true), ("a\nb\n", true), ("a\nb", false)] {
            let mut typing = UserTyping::default();
            typing.track_draft(&typed("half"), now);

            assert_eq!(typing.track_draft(&typed(text), now), ends, "{text:?}");
            assert_eq!(typing.drafting(now), !ends, "{text:?}");
        }

        let mut typing = UserTyping::default();
        typing.track_draft(&TerminalInput::Paste("first\nsecond".to_owned()), now);
        assert!(typing.drafting(now));
    }

    #[test]
    fn shift_or_alt_with_enter_keeps_the_draft() {
        let now = Instant::now();

        for (shift, alt) in [(true, false), (false, true)] {
            let mut typing = UserTyping::default();
            typing.track_draft(&typed("half"), now);

            let enter = TerminalInput::Key(swarm_term::Key {
                name: "enter".to_owned(),
                modifiers: swarm_term::Modifiers {
                    shift,
                    alt,
                    ..swarm_term::Modifiers::default()
                },
                text: None,
                repeat: false,
            });

            assert!(!typing.track_draft(&enter, now), "{shift} {alt}");
            assert!(typing.drafting(now), "{shift} {alt}");
        }
    }

    #[test]
    fn keys_that_type_nothing_do_not_start_a_draft() {
        let mut typing = UserTyping::default();
        let now = Instant::now();

        typing.track_draft(&key("up", None), now);
        typing.track_draft(&TerminalInput::Focus(true), now);

        assert!(!typing.drafting(now));
    }

    #[test]
    fn a_draft_holds_messages_back_for_sixty_seconds_after_the_last_key() {
        let mut typing = UserTyping::default();
        let start = Instant::now();

        typing.track_draft(&typed("a"), start);
        typing.track_draft(&typed("b"), start + Duration::from_secs(30));

        assert!(typing.drafting(start + Duration::from_secs(89)));
        assert!(!typing.drafting(start + Duration::from_secs(90)));
        assert_eq!(
            typing.draft_remaining(start + Duration::from_secs(80)),
            Some(Duration::from_secs(10))
        );
    }

    #[test]
    fn nothing_is_typed_into_a_line_the_user_is_writing() {
        let mut agent = live(AgentKind::ClaudeCode, ProgramState::Idle);
        let start = Instant::now();
        agent.typing.track_draft(&typed("half"), start);

        assert!(!agent.takes_messages(start + Duration::from_secs(59)));
        assert!(agent.takes_messages(start + DRAFT_PATIENCE));

        agent.typing.track_draft(&key("enter", None), start);
        assert!(agent.takes_messages(start + Duration::from_secs(1)));
    }

    #[test]
    fn the_draft_retry_starts_once() {
        let mut typing = UserTyping::default();

        assert!(typing.begin_retry());
        assert!(!typing.begin_retry());

        typing.retry_pending = false;
        assert!(typing.begin_retry());
    }

    #[test]
    fn a_blocked_agent_is_waited_out_without_a_time_limit() {
        let polls = std::sync::atomic::AtomicU32::new(0);

        let ended = wait_out_block(
            || {
                if polls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 5 {
                    Waiting::Blocked
                } else {
                    Waiting::Other
                }
            },
            Duration::from_millis(1),
        );

        assert!(ended);
        assert_eq!(polls.load(std::sync::atomic::Ordering::Relaxed), 6);
    }

    #[test]
    fn an_agent_that_ends_while_blocked_ends_the_wait_with_false() {
        let polls = std::sync::atomic::AtomicU32::new(0);

        let ended = wait_out_block(
            || {
                if polls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 2 {
                    Waiting::Blocked
                } else {
                    Waiting::Gone
                }
            },
            Duration::from_millis(1),
        );

        assert!(!ended);
    }

    #[test]
    fn an_agent_that_is_not_blocked_is_not_waited_for() {
        let start = Instant::now();

        assert!(wait_out_block(|| Waiting::Other, Duration::from_secs(5)));
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    fn member(role: AgentRole, lifecycle: AgentLifecycle, status: AgentStatus) -> AgentInfo {
        AgentInfo {
            role,
            lifecycle,
            status,
            ..live(AgentKind::ClaudeCode, ProgramState::Idle).info
        }
    }

    fn done(agents: &[AgentInfo]) -> bool {
        workers_done(agents, false)
    }

    fn worker(lifecycle: AgentLifecycle, status: AgentStatus) -> AgentInfo {
        member(AgentRole::Worker, lifecycle, status)
    }

    #[test]
    fn a_task_without_workers_is_done_and_workerless() {
        assert!(done(&[]));
        assert!(workerless(&[member(
            AgentRole::Orchestrator,
            AgentLifecycle::Running,
            AgentStatus::Idle
        )]));
    }

    #[test]
    fn a_story_writer_is_no_worker_for_the_workerless_rule() {
        let writer = AgentInfo {
            story_writer: true,
            ..worker(AgentLifecycle::Running, AgentStatus::Idle)
        };

        assert!(workerless(std::slice::from_ref(&writer)));
        assert!(!workerless(&[
            writer,
            worker(AgentLifecycle::Running, AgentStatus::Idle)
        ]));
    }

    #[test]
    fn a_workerless_watch_is_ready_again_when_the_orchestrator_works() {
        let mut watch = ReviewWatch {
            swarm: Swarm::Workerless,
            sent: true,
            ..ReviewWatch::default()
        };

        watch.orchestrator_changed(false, false);

        assert!(!watch.sent);
    }

    #[test]
    fn the_orchestrator_working_does_not_reset_a_watch_with_workers() {
        let mut watch = ReviewWatch {
            sent: true,
            ..ReviewWatch::default()
        };

        watch.orchestrator_changed(false, false);

        assert!(watch.sent);
    }

    #[test]
    fn a_story_writer_working_does_not_reset_a_workerless_round() {
        let mut watch = ReviewWatch {
            swarm: Swarm::Workerless,
            sent: true,
            ..ReviewWatch::default()
        };

        watch.worker_worked(true);

        assert!(watch.sent);
    }

    #[test]
    fn a_skipped_claim_is_not_made_again_until_the_orchestrator_works() {
        let mut watch = ReviewWatch {
            swarm: Swarm::Workerless,
            sent: true,
            ..ReviewWatch::default()
        };

        watch.orchestrator_changed(true, false);
        assert!(watch.sent);

        watch.orchestrator_changed(false, false);
        assert!(!watch.sent);
    }

    #[test]
    fn many_updates_of_a_resting_orchestrator_after_a_skip_run_the_hook_once() {
        let (agents, task, _frames) = agents_with_a_client();
        let orchestrator = register_in(&agents, &task, None).expect("register");
        set_lifecycle(&agents, orchestrator.id, AgentLifecycle::Running);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        agents.on_ready(Arc::new(move |_| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));

        for _ in 0..5 {
            lock(&agents.reviews)
                .entry(task.id)
                .or_default()
                .orchestrator_changed(true, false);
            agents.send_review_if_ready(task.id);
            sleep_for(SHORT);
        }

        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn the_head_of_a_notice_is_remembered() {
        let (agents, task, frames) = agents_with_a_client();
        let mut ready = held_ready(&agents, &task, 1);
        ready.head = Some("abc".to_owned());

        agents.send_ready_notice(&ready);

        assert_eq!(agents.notified_head(task.id).as_deref(), Some("abc"));
        assert_eq!(notices(&frames).len(), 1);
    }

    #[test]
    fn a_working_blocked_or_starting_worker_is_not_done() {
        let running = |status| [worker(AgentLifecycle::Running, status)];

        assert!(!done(&running(AgentStatus::Working)));
        assert!(!done(&running(AgentStatus::Blocked(
            swarm_term::BlockedKind::Permission
        ))));
        assert!(!done(&running(AgentStatus::Unknown)));
        assert!(!done(&[worker(
            AgentLifecycle::Starting,
            AgentStatus::Unknown
        )]));
    }

    #[test]
    fn idle_done_and_failed_workers_are_done() {
        for status in [AgentStatus::Idle, AgentStatus::Done, AgentStatus::Error] {
            assert!(
                done(&[worker(AgentLifecycle::Running, status)]),
                "{status:?}"
            );
        }
    }

    #[test]
    fn a_worker_that_ended_is_done_even_with_a_stale_status() {
        for lifecycle in [AgentLifecycle::Resumable, AgentLifecycle::Stopped] {
            assert!(done(&[worker(lifecycle, AgentStatus::Working)]));
        }
    }

    #[test]
    fn one_busy_worker_among_done_ones_is_not_done() {
        assert!(!done(&[
            worker(AgentLifecycle::Running, AgentStatus::Done),
            worker(AgentLifecycle::Running, AgentStatus::Working),
        ]));
    }

    #[test]
    fn a_watch_is_ready_only_while_the_orchestrator_rests_and_nothing_was_sent() {
        let mut watch = ReviewWatch::default();
        assert!(!watch.may_be_ready(Instant::now()));

        watch.orchestrator_changed(true, false);
        assert!(watch.may_be_ready(Instant::now()));

        watch.sent = true;
        assert!(!watch.may_be_ready(Instant::now()));

        watch.sent = false;
        watch.orchestrator_changed(false, false);
        assert!(!watch.may_be_ready(Instant::now()));
    }

    #[test]
    fn an_orchestrator_that_began_to_rest_with_a_question_stays_not_ready_until_it_works() {
        let mut watch = ReviewWatch::default();

        watch.orchestrator_changed(true, true);
        watch.orchestrator_changed(true, false);
        assert!(!watch.may_be_ready(Instant::now()));

        watch.orchestrator_changed(false, false);
        watch.orchestrator_changed(true, false);
        assert!(watch.may_be_ready(Instant::now()));
    }

    #[test]
    fn a_worker_working_makes_the_next_rest_news_again() {
        let mut watch = ReviewWatch {
            sent: true,
            ..ReviewWatch::default()
        };

        watch.worker_worked(false);

        assert!(!watch.sent);
    }

    fn waiting(fingerprint: u64) -> ReviewWatch {
        ReviewWatch {
            resting: true,
            story: StoryHold::Waiting(fingerprint),
            ..ReviewWatch::default()
        }
    }

    #[test]
    fn a_watch_that_waits_for_a_story_is_not_ready() {
        assert!(!waiting(7).may_be_ready(Instant::now()));
    }

    #[test]
    fn an_orchestrator_that_works_turns_waiting_into_asked() {
        let mut watch = waiting(7);

        watch.orchestrator_changed(false, false);

        assert_eq!(watch.story, StoryHold::Asked(7));
    }

    #[test]
    fn an_orchestrator_that_keeps_resting_stays_waiting() {
        let mut watch = waiting(7);

        watch.orchestrator_changed(true, false);

        assert_eq!(watch.story, StoryHold::Waiting(7));
    }

    #[test]
    fn a_worker_working_turns_waiting_into_asked_and_clears_sent() {
        let mut watch = ReviewWatch {
            sent: true,
            ..waiting(7)
        };

        watch.worker_worked(false);

        assert_eq!(watch.story, StoryHold::Asked(7));
        assert!(!watch.sent);
    }

    #[test]
    fn a_watch_that_asked_for_a_story_is_ready_again_once_it_rests() {
        let mut watch = waiting(7);
        watch.orchestrator_changed(false, false);
        watch.orchestrator_changed(true, false);

        assert!(watch.may_be_ready(Instant::now()));
    }

    fn claimed(claim: u64) -> ReviewWatch {
        ReviewWatch {
            resting: true,
            sent: true,
            claim,
            ..ReviewWatch::default()
        }
    }

    const LATER: Duration = Duration::from_secs(3_600);

    #[test]
    fn a_current_claim_is_held() {
        let mut watch = claimed(2);

        assert!(watch.hold(2, 7, Instant::now() + LATER));
        assert_eq!(watch.story, StoryHold::Waiting(7));
        assert!(!watch.sent);
    }

    #[test]
    fn a_hold_past_its_deadline_is_ready_while_the_orchestrator_rests() {
        let mut watch = claimed(2);
        let now = Instant::now();
        let deadline = now + SHORT;
        assert!(watch.hold(2, 7, deadline));

        assert!(!watch.may_be_ready(now));
        assert!(watch.may_be_ready(deadline));
    }

    #[test]
    fn a_timed_out_hold_counts_as_asked_and_forgets_its_deadline() {
        let mut watch = claimed(2);
        assert!(watch.hold(2, 7, Instant::now()));

        watch.time_out();

        assert_eq!(watch.story, StoryHold::Asked(7));
        assert!(!watch.overdue(Instant::now() + LATER));
    }

    #[test]
    fn a_hold_waits_for_its_claim_and_fingerprint_until_the_notice_is_sent() {
        let mut watch = claimed(2);
        assert!(watch.hold(2, 7, Instant::now()));

        assert!(watch.waits_for(2, 7));
        assert!(!watch.waits_for(3, 7));
        assert!(!watch.waits_for(2, 8));

        watch.sent = true;
        assert!(!watch.waits_for(2, 7));
    }

    #[test]
    fn a_stale_claim_neither_announces_nor_holds() {
        let mut watch = claimed(2);

        assert!(!watch.holds(1));
        assert!(!watch.hold(1, 7, Instant::now()));
        assert!(watch.sent);
        assert_eq!(watch.story, StoryHold::NotAsked);
    }

    #[test]
    fn a_claim_is_not_held_once_the_orchestrator_stopped_resting() {
        let mut watch = claimed(2);
        watch.orchestrator_changed(false, false);

        assert!(!watch.holds(2));
        assert!(!watch.hold(2, 7, Instant::now()));
        assert_eq!(watch.story, StoryHold::NotAsked);
    }

    #[test]
    fn equal_tokens_match() {
        assert!(same_token("abc123", "abc123"));
    }

    #[test]
    fn a_different_token_is_refused() {
        assert!(!same_token("abc123", "abc124"));
    }

    #[test]
    fn a_token_of_another_length_is_refused() {
        assert!(!same_token("abc123", "abc12"));
    }

    #[test]
    fn an_empty_token_does_not_match_a_real_one() {
        assert!(!same_token("abc123", ""));
    }

    fn agents_with_a_task() -> (Arc<Agents>, TaskInfo) {
        let (agents, task, _frames) = agents_with_a_client();

        (agents, task)
    }

    /// Like [`agents_with_a_task`], with a connected client; `frames` holds what the
    /// client was sent.
    fn agents_with_a_client() -> (Arc<Agents>, TaskInfo, flume::Receiver<Frame>) {
        agents_with_settings(None)
    }

    /// Like [`agents_with_a_client`], reading the settings from `settings`.
    fn agents_with_settings(
        settings: Option<PathBuf>,
    ) -> (Arc<Agents>, TaskInfo, flume::Receiver<Frame>) {
        use swarm_core::store::NewTask;

        let store = Store::open_in_memory().expect("store");
        let project = store
            .add_project(Path::new("/repo"), "repo")
            .expect("project");
        let task = store
            .add_task(&NewTask {
                project: project.id,
                name: "Task",
                branch: "swarm/task",
                base: "main",
                pr_base: "main",
                worktree: Path::new("/repo/.worktrees/task"),
                ports: &[],
                branch_source: swarm_protocol::BranchSource::Derived,
            })
            .expect("task");
        let store = Arc::new(Mutex::new(store));
        let clients = Arc::new(Clients::default());
        let (sender, frames) = flume::unbounded();
        clients.add(&Arc::new(ClientSink::new(1, sender, None)));
        let terminals = Terminals::new(Arc::clone(&store));
        let messages = Messages::new(Arc::clone(&store), Arc::clone(&clients));

        let agents = Agents::new(
            AgentConfig {
                data_dir: PathBuf::from("/tmp/none-data"),
                socket: PathBuf::from("/tmp/none.sock"),
                settings,
                swarm: PathBuf::from("/tmp/swarm"),
                github: Github::with_folders(PathBuf::from("/tmp/none-bin"), None, Vec::new()),
            },
            store,
            terminals,
            clients,
            messages,
        );

        (agents, task, frames)
    }

    fn register_in(agents: &Agents, task: &TaskInfo, asker: Option<AgentId>) -> Result<AgentInfo> {
        let plan = test_plan(AgentKind::ClaudeCode, AgentRole::Orchestrator);

        agents.register_asked_by(asker, &Place::of_task(task), plan)
    }

    /// What `on_started` does before the hub is known: the agent has a terminal that
    /// no stop can reach.
    fn start_without_a_hub(agents: &Agents, id: AgentId) {
        agents.update(id, |live| {
            live.info.terminal = Some(TerminalId(99));

            true
        });
    }

    #[test]
    fn a_stop_all_that_found_no_hub_is_seen_when_the_process_has_started() {
        let (agents, task) = agents_with_a_task();
        let agent = register_in(&agents, &task, None).expect("register");
        start_without_a_hub(&agents, agent.id);
        assert!(!agents.ended_while_starting(agent.id, agent.task));

        agents.stop_all();

        assert!(agents.ended_while_starting(agent.id, agent.task));
    }

    #[test]
    fn an_exit_that_found_no_hub_is_seen_when_the_process_has_started() {
        let (agents, task) = agents_with_a_task();
        let agent = register_in(&agents, &task, None).expect("register");
        start_without_a_hub(&agents, agent.id);

        agents.exit(agent.id);

        assert!(agents.ended_while_starting(agent.id, agent.task));
    }

    #[test]
    fn a_close_that_began_is_seen_when_the_process_has_started() {
        let (agents, task) = agents_with_a_task();
        let agent = register_in(&agents, &task, None).expect("register");
        start_without_a_hub(&agents, agent.id);
        assert!(!agents.ended_while_starting(agent.id, agent.task));

        assert!(agents.begin_close(task.id));

        assert!(agents.ended_while_starting(agent.id, agent.task));
        assert!(
            lock(&agents.live)[&agent.id].stop_requested,
            "it ends as stopped, not resumable"
        );
    }

    #[test]
    fn an_agent_that_was_removed_is_seen_when_the_process_has_started() {
        let (agents, task) = agents_with_a_task();
        let agent = register_in(&agents, &task, None).expect("register");

        agents.stop_all();

        assert!(agents.ended_while_starting(agent.id, agent.task));
    }

    #[test]
    fn an_agent_the_user_stopped_cannot_register_another() {
        let (agents, task) = agents_with_a_task();
        let asker = register_in(&agents, &task, None).expect("register");
        start_without_a_hub(&agents, asker.id);
        assert!(!agents.is_stopped(asker.id));
        let before = lock(&agents.store).list_agents(task.id).expect("list");

        agents.stop_all();
        let refused = register_in(&agents, &task, Some(asker.id));

        assert!(agents.is_stopped(asker.id));
        let error = refused.expect_err("refused");
        assert_eq!(error.to_string(), STOPPED_BY_USER);
        assert_eq!(
            lock(&agents.store).list_agents(task.id).expect("list"),
            before,
            "no row is left"
        );
        assert_eq!(lock(&agents.live).len(), 1);
    }

    #[test]
    fn an_agent_that_is_gone_cannot_register_another() {
        let (agents, task) = agents_with_a_task();

        assert!(agents.is_stopped(AgentId(404)));
        assert!(register_in(&agents, &task, Some(AgentId(404))).is_err());
    }

    #[test]
    fn a_running_agent_registers_another() {
        let (agents, task) = agents_with_a_task();
        let asker = register_in(&agents, &task, None).expect("register");

        let another = register_in(&agents, &task, Some(asker.id));

        assert!(another.is_ok());
        assert_eq!(lock(&agents.live).len(), 2);
    }

    fn notices(frames: &flume::Receiver<Frame>) -> Vec<Notice> {
        frames
            .try_iter()
            .filter_map(|frame| {
                match read::<Event>(&mut &frame[..], &mut Vec::new()).expect("event") {
                    Event::Notice { notice } => Some(notice),
                    _ => None,
                }
            })
            .collect()
    }

    fn set_lifecycle(agents: &Agents, id: AgentId, lifecycle: AgentLifecycle) {
        agents.update(id, |live| {
            live.info.lifecycle = lifecycle;

            true
        });
    }

    fn register_story_worker(agents: &Agents, task: &TaskInfo, writer: bool) -> AgentInfo {
        let mut plan = test_plan(AgentKind::ClaudeCode, AgentRole::Worker);
        plan.story_writer = writer;

        agents
            .register_asked_by(None, &Place::of_task(task), plan)
            .expect("register a worker")
    }

    fn held_ready(agents: &Arc<Agents>, task: &TaskInfo, claim: u64) -> ReviewReady {
        *lock(&agents.story_wait) = SHORT;
        let orchestrator = register_in(agents, task, None).expect("register");
        set_lifecycle(agents, orchestrator.id, AgentLifecycle::Running);
        let worker = register_story_worker(agents, task, false);
        set_lifecycle(agents, worker.id, AgentLifecycle::Stopped);
        let orchestrator = lock(&agents.store)
            .list_agents(task.id)
            .expect("list")
            .into_iter()
            .find(|agent| agent.role == AgentRole::Orchestrator)
            .expect("orchestrator");
        lock(&agents.reviews).insert(
            task.id,
            ReviewWatch {
                resting: true,
                sent: true,
                claim,
                ..ReviewWatch::default()
            },
        );

        ReviewReady {
            task: task.id,
            orchestrator,
            name: "Task".to_owned(),
            claim,
            swarm: Swarm::WithWorkers,
            head: None,
        }
    }

    #[test]
    fn a_hold_without_a_story_after_the_wait_sends_the_ready_notice_once() {
        let (agents, task, frames) = agents_with_a_client();
        let ready = held_ready(&agents, &task, 1);

        assert!(agents.hold_review(&ready, 7));
        assert!(notices(&frames).is_empty());
        sleep_for(SHORT * 10);
        let sent = notices(&frames);

        assert_eq!(texts(&sent), [(NoticeKind::ReadyForReview, "Task")]);
        assert_eq!(agents.story_asked(task.id), Some(7));
        sleep_for(SHORT * 3);
        assert!(notices(&frames).is_empty());
    }

    #[test]
    fn a_hold_that_was_released_before_the_wait_sends_no_second_notice() {
        let (agents, task, frames) = agents_with_a_client();
        let ready = held_ready(&agents, &task, 1);
        assert!(agents.hold_review(&ready, 7));

        agents.release_hold(&ready, 7);
        agents.send_ready_notice(&ready);
        sleep_for(SHORT * 10);

        assert_eq!(notices(&frames).len(), 1);
    }

    #[test]
    fn a_hold_of_an_older_claim_sends_nothing_after_the_wait() {
        let (agents, task, frames) = agents_with_a_client();
        let ready = held_ready(&agents, &task, 1);
        assert!(agents.hold_review(&ready, 7));

        lock(&agents.reviews).entry(task.id).or_default().claim = 2;
        sleep_for(SHORT * 10);

        assert!(notices(&frames).is_empty());
    }

    fn watch_of(agents: &Agents, task: TaskId) -> MutexGuard<'_, HashMap<TaskId, ReviewWatch>> {
        let reviews = lock(&agents.reviews);
        assert!(reviews.contains_key(&task));

        reviews
    }

    /// A held round with a busy story writer. The orchestrator works.
    fn held_with_a_busy_writer(agents: &Arc<Agents>, task: &TaskInfo) -> (ReviewReady, AgentInfo) {
        let ready = held_ready(agents, task, 1);
        let writer = register_story_worker(agents, task, true);
        assert!(agents.hold_review(&ready, 7));
        watch_of(agents, task.id)
            .get_mut(&task.id)
            .expect("watch")
            .orchestrator_changed(false, false);

        (ready, writer)
    }

    fn orchestrator_rests(agents: &Agents, task: TaskId) {
        watch_of(agents, task)
            .get_mut(&task)
            .expect("watch")
            .orchestrator_changed(true, false);
    }

    #[test]
    fn a_busy_orchestrator_at_the_deadline_gets_the_notice_when_it_rests() {
        let (agents, task, frames) = agents_with_a_client();
        held_with_a_busy_writer(&agents, &task);

        sleep_for(SHORT * 10);
        assert!(notices(&frames).is_empty());
        orchestrator_rests(&agents, task.id);
        agents.send_review_if_ready(task.id);
        sleep_for(SHORT * 5);

        assert_eq!(
            texts(&notices(&frames)),
            [(NoticeKind::ReadyForReview, "Task")]
        );
    }

    #[test]
    fn the_timer_sends_the_notice_once_a_busy_orchestrator_rests_after_the_deadline() {
        let (agents, task, frames) = agents_with_a_client();
        held_with_a_busy_writer(&agents, &task);

        sleep_for(SHORT * 10);
        orchestrator_rests(&agents, task.id);
        sleep_for(SHORT * 10);

        assert_eq!(
            texts(&notices(&frames)),
            [(NoticeKind::ReadyForReview, "Task")]
        );
        sleep_for(SHORT * 5);
        assert!(notices(&frames).is_empty());
    }

    #[test]
    fn a_hung_story_writer_does_not_block_the_notice_after_the_deadline() {
        let (agents, task, frames) = agents_with_a_client();
        let ready = held_ready(&agents, &task, 1);
        register_story_worker(&agents, &task, true);
        assert!(agents.hold_review(&ready, 7));

        sleep_for(SHORT * 10);

        assert_eq!(
            texts(&notices(&frames)),
            [(NoticeKind::ReadyForReview, "Task")]
        );
    }

    #[test]
    fn a_busy_story_writer_blocks_the_notice_before_the_deadline() {
        let (agents, task, frames) = agents_with_a_client();
        let (_, _writer) = held_with_a_busy_writer(&agents, &task);
        *lock(&agents.story_wait) = Duration::from_secs(3_600);
        watch_of(&agents, task.id)
            .get_mut(&task.id)
            .expect("watch")
            .deadline = Some(Instant::now() + Duration::from_secs(3_600));

        orchestrator_rests(&agents, task.id);
        agents.send_review_if_ready(task.id);

        assert!(notices(&frames).is_empty());
    }

    #[test]
    fn a_story_posted_before_the_deadline_leaves_no_timeout_notice() {
        let (agents, task, frames) = agents_with_a_client();
        let (_, writer) = held_with_a_busy_writer(&agents, &task);
        *lock(&agents.story_wait) = SHORT * 10;
        watch_of(&agents, task.id)
            .get_mut(&task.id)
            .expect("watch")
            .deadline = Some(Instant::now() + SHORT * 10);

        set_lifecycle(&agents, writer.id, AgentLifecycle::Stopped);
        orchestrator_rests(&agents, task.id);
        agents.send_review_if_ready(task.id);
        assert_eq!(notices(&frames).len(), 1);
        sleep_for(SHORT * 20);

        assert!(notices(&frames).is_empty());
    }

    #[test]
    fn a_story_ask_is_recorded_once_and_never_over_a_waiting_hold() {
        let (agents, task, _frames) = agents_with_a_client();

        assert!(agents.mark_story_asked(task.id, 7));
        assert!(!agents.mark_story_asked(task.id, 7));
        assert!(agents.mark_story_asked(task.id, 8));
        lock(&agents.reviews).entry(task.id).or_default().story = StoryHold::Waiting(9);

        assert!(!agents.mark_story_asked(task.id, 10));
        assert_eq!(agents.story_asked(task.id), Some(9));
    }

    #[test]
    fn an_ask_that_could_not_be_sent_can_be_asked_again() {
        let (agents, task, _frames) = agents_with_a_client();
        assert!(agents.mark_story_asked(task.id, 7));

        agents.forget_story_ask(task.id, 7);

        assert!(agents.mark_story_asked(task.id, 7));
    }

    fn texts(notices: &[Notice]) -> Vec<(NoticeKind, &str)> {
        notices
            .iter()
            .map(|notice| (notice.kind, notice.text.as_str()))
            .collect()
    }

    fn report(agents: &Arc<Agents>, id: AgentId, state: ProgramState, message: Option<&str>) {
        let status = ProgramStatus {
            state,
            message: message.map(str::to_owned),
        };

        agents.output(id, &TerminalOutput::ProgramStatus(status));
    }

    fn stop_failure(agents: &Arc<Agents>, id: AgentId, error: &str) {
        agents.hook(
            id,
            &serde_json::json!({"hook_event_name": "StopFailure", "error": error}),
        );
    }

    #[test]
    fn an_agent_that_fails_to_start_is_one_broke_notice() {
        let (agents, task, frames) = agents_with_a_client();
        let agent = register_in(&agents, &task, None).expect("register");

        agents.fail(agent.id, "Command not found");

        let notices = notices(&frames);
        assert_eq!(
            texts(&notices),
            [(NoticeKind::Broke, "Failed to start: Command not found")]
        );
        assert_eq!(notices[0].agent, agent.id);
        assert_eq!(notices[0].task, Some(task.id));
        assert_eq!(notices[0].project, task.project);
    }

    #[test]
    fn an_agent_that_failed_already_fails_to_start_only_once() {
        let (agents, task, frames) = agents_with_a_client();
        let agent = register_in(&agents, &task, None).expect("register");

        agents.fail(agent.id, "Cannot start");
        agents.fail(agent.id, "Cannot start");

        assert_eq!(notices(&frames).len(), 1);
    }

    #[test]
    fn a_start_failure_that_ended_on_purpose_is_no_broke() {
        type Ending = (&'static str, fn(&Agents, &TaskInfo, AgentId));
        let endings: [Ending; 4] = [
            ("the user stopped it", |agents, _, id| {
                lock(&agents.live)
                    .get_mut(&id)
                    .expect("live")
                    .stopped_by_user = true;
            }),
            ("a stop was requested", |agents, _, id| {
                lock(&agents.live)
                    .get_mut(&id)
                    .expect("live")
                    .stop_requested = true;
            }),
            ("the task is closing", |agents, task, _| {
                assert!(agents.begin_close(task.id));
            }),
            ("the daemon stops", |agents, _, _| agents.begin_shutdown()),
        ];

        for (name, end) in endings {
            let (agents, task, frames) = agents_with_a_client();
            let agent = register_in(&agents, &task, None).expect("register");
            end(&agents, &task, agent.id);

            agents.fail(agent.id, "Cannot start");

            assert!(notices(&frames).is_empty(), "{name}");
        }
    }

    #[test]
    fn an_osc_error_is_a_broke_notice_with_the_status_text() {
        let (agents, task, frames) = agents_with_a_client();
        let agent = register_in(&agents, &task, None).expect("register");

        report(
            &agents,
            agent.id,
            ProgramState::Error,
            Some("usage limit reached"),
        );

        let notices = notices(&frames);
        assert_eq!(
            texts(&notices),
            [(NoticeKind::Broke, "usage limit reached")]
        );
        assert_eq!(notices[0].agent, agent.id);
        assert_eq!(notices[0].task, Some(task.id));
    }

    #[test]
    fn an_osc_error_without_text_is_a_broke_notice_with_a_short_reason() {
        let (agents, task, frames) = agents_with_a_client();
        let agent = register_in(&agents, &task, None).expect("register");

        report(&agents, agent.id, ProgramState::Error, None);

        assert_eq!(texts(&notices(&frames)), [(NoticeKind::Broke, "Failed")]);
    }

    #[test]
    fn an_osc_error_is_one_broke_notice_per_error_spell() {
        let (agents, task, frames) = agents_with_a_client();
        let agent = register_in(&agents, &task, None).expect("register");

        report(&agents, agent.id, ProgramState::Error, Some("first"));
        report(&agents, agent.id, ProgramState::Error, Some("first"));
        report(&agents, agent.id, ProgramState::Error, Some("changed"));
        assert_eq!(texts(&notices(&frames)), [(NoticeKind::Broke, "first")]);

        report(&agents, agent.id, ProgramState::Working, None);
        report(&agents, agent.id, ProgramState::Error, Some("second"));
        assert_eq!(texts(&notices(&frames)), [(NoticeKind::Broke, "second")]);
    }

    #[test]
    fn an_osc_error_and_a_stop_failure_hook_are_one_broke_notice_in_either_order() {
        let (agents, task, frames) = agents_with_a_client();
        let agent = register_in(&agents, &task, None).expect("register");
        report(&agents, agent.id, ProgramState::Working, None);

        report(&agents, agent.id, ProgramState::Error, Some("from osc"));
        stop_failure(&agents, agent.id, "from hook");
        assert_eq!(texts(&notices(&frames)), [(NoticeKind::Broke, "from osc")]);

        report(&agents, agent.id, ProgramState::Working, None);
        stop_failure(&agents, agent.id, "from hook");
        report(&agents, agent.id, ProgramState::Error, Some("from osc"));
        assert_eq!(texts(&notices(&frames)), [(NoticeKind::Broke, "from hook")]);
    }

    #[test]
    fn an_osc_error_of_an_agent_that_ends_on_purpose_is_no_broke() {
        let (agents, task, frames) = agents_with_a_client();
        let agent = register_in(&agents, &task, None).expect("register");
        assert!(agents.begin_close(task.id));

        report(&agents, agent.id, ProgramState::Error, Some("closing"));

        assert!(notices(&frames).is_empty());
    }

    fn crash(agents: &Arc<Agents>, id: AgentId, code: u32) {
        agents.exited(id, Some(&ExitStatus::Code(code)));
    }

    #[test]
    fn a_plain_crash_is_one_broke_notice() {
        let (agents, task, frames) = agents_with_a_client();
        let agent = register_in(&agents, &task, None).expect("register");
        report(&agents, agent.id, ProgramState::Working, None);

        crash(&agents, agent.id, 1);

        let notices = notices(&frames);
        assert_eq!(texts(&notices), [(NoticeKind::Broke, "Exited with code 1")]);
        assert_eq!(notices[0].agent, agent.id);
    }

    #[test]
    fn an_error_spell_that_ends_in_a_crash_is_one_broke_notice() {
        let (agents, task, frames) = agents_with_a_client();

        let osc_agent = register_in(&agents, &task, None).expect("register");
        report(&agents, osc_agent.id, ProgramState::Working, None);
        report(
            &agents,
            osc_agent.id,
            ProgramState::Error,
            Some("usage limit reached"),
        );
        crash(&agents, osc_agent.id, 1);
        assert_eq!(
            texts(&notices(&frames)),
            [(NoticeKind::Broke, "usage limit reached")]
        );

        let hook_agent = register_in(&agents, &task, None).expect("register");
        report(&agents, hook_agent.id, ProgramState::Working, None);
        stop_failure(&agents, hook_agent.id, "rate_limit");
        agents.exited(
            hook_agent.id,
            Some(&ExitStatus::Signal("Terminated".to_owned())),
        );
        assert_eq!(
            texts(&notices(&frames)),
            [(NoticeKind::Broke, "rate_limit")]
        );
    }

    #[test]
    fn a_crash_after_an_error_spell_ended_is_a_new_broke_notice() {
        let (agents, task, frames) = agents_with_a_client();
        let agent = register_in(&agents, &task, None).expect("register");
        report(&agents, agent.id, ProgramState::Error, Some("first"));

        report(&agents, agent.id, ProgramState::Working, None);
        crash(&agents, agent.id, 1);

        assert_eq!(
            texts(&notices(&frames)),
            [
                (NoticeKind::Broke, "first"),
                (NoticeKind::Broke, "Exited with code 1")
            ]
        );
    }

    fn stored_status(agents: &Agents, id: AgentId) -> AgentStatus {
        lock(&agents.store)
            .agent(id)
            .expect("read")
            .expect("stored")
            .info
            .status
    }

    /// Claude Code catches the stop's SIGHUP and exits with 128 + 1.
    const HANGUP_EXIT: u32 = 129;

    #[test]
    fn a_worker_stopped_on_purpose_that_exits_non_zero_is_no_error() {
        type Ending = (&'static str, fn(&Arc<Agents>, &TaskInfo, AgentId));
        let endings: [Ending; 4] = [
            ("swarm stop", |agents, _, id| agents.stop_one(id)),
            ("swarm exit", |agents, _, id| agents.exit(id)),
            ("the task is closing", |agents, task, _| {
                assert!(agents.begin_close(task.id));
            }),
            ("the daemon stops", |agents, _, _| agents.begin_shutdown()),
        ];

        for (name, end) in endings {
            let (agents, task, frames) = agents_with_a_client();
            let (_, worker) = a_swarm(&agents, &task);
            start_without_a_hub(&agents, worker.id);
            report(&agents, worker.id, ProgramState::Working, None);
            end(&agents, &task, worker.id);

            crash(&agents, worker.id, HANGUP_EXIT);

            assert_ne!(
                stored_status(&agents, worker.id),
                AgentStatus::Error,
                "{name}"
            );
            let broke = texts(&notices(&frames))
                .into_iter()
                .any(|(kind, _)| kind == NoticeKind::Broke);
            assert!(!broke, "{name}");
        }
    }

    #[test]
    fn a_worker_that_exits_non_zero_by_itself_is_an_error() {
        let (agents, task, frames) = agents_with_a_client();
        let (_, worker) = a_swarm(&agents, &task);
        start_without_a_hub(&agents, worker.id);
        report(&agents, worker.id, ProgramState::Working, None);

        crash(&agents, worker.id, HANGUP_EXIT);

        assert_eq!(stored_status(&agents, worker.id), AgentStatus::Error);
        assert_eq!(
            texts(&notices(&frames)),
            [(NoticeKind::Broke, "Exited with code 129")]
        );
    }

    fn register_worker(agents: &Agents, task: &TaskInfo) -> AgentInfo {
        let plan = test_plan(AgentKind::ClaudeCode, AgentRole::Worker);

        agents
            .register_asked_by(None, &Place::of_task(task), plan)
            .expect("register")
    }

    /// An orchestrator and a worker whose processes run.
    fn a_swarm(agents: &Agents, task: &TaskInfo) -> (AgentInfo, AgentInfo) {
        let orchestrator = register_in(agents, task, None).expect("register");
        let worker = register_worker(agents, task);

        for id in [orchestrator.id, worker.id] {
            agents.update(id, |live| {
                live.info.lifecycle = AgentLifecycle::Running;

                true
            });
        }

        (orchestrator, worker)
    }

    fn ready_texts(notices: &[Notice]) -> Vec<(NoticeKind, &str)> {
        texts(notices)
            .into_iter()
            .filter(|(kind, _)| *kind == NoticeKind::ReadyForReview)
            .collect()
    }

    #[test]
    fn a_worker_that_finishes_after_the_orchestrator_rests_gives_ready_for_review() {
        let (agents, task, frames) = agents_with_a_client();
        let (orchestrator, worker) = a_swarm(&agents, &task);
        report(&agents, worker.id, ProgramState::Working, None);
        report(&agents, orchestrator.id, ProgramState::Idle, None);
        assert!(notices(&frames).is_empty(), "the worker is busy");

        report(&agents, worker.id, ProgramState::Done, None);

        let sent = notices(&frames);
        assert_eq!(texts(&sent), [(NoticeKind::ReadyForReview, "Task")]);
        assert_eq!(sent[0].agent, orchestrator.id);

        report(&agents, worker.id, ProgramState::Idle, None);
        report(&agents, orchestrator.id, ProgramState::Done, None);
        assert!(notices(&frames).is_empty(), "once per round of work");
    }

    #[test]
    fn a_worker_that_ends_after_the_orchestrator_rests_gives_ready_for_review() {
        let (agents, task, frames) = agents_with_a_client();
        let (orchestrator, worker) = a_swarm(&agents, &task);
        report(&agents, worker.id, ProgramState::Working, None);
        report(&agents, orchestrator.id, ProgramState::Idle, None);
        assert!(notices(&frames).is_empty(), "the worker is busy");

        crash(&agents, worker.id, 0);

        assert_eq!(
            ready_texts(&notices(&frames)),
            [(NoticeKind::ReadyForReview, "Task")]
        );
    }

    #[test]
    fn a_worker_that_leaves_a_prompt_after_the_orchestrator_rests_gives_ready_for_review() {
        let (agents, task, frames) = agents_with_a_client();
        let (orchestrator, worker) = a_swarm(&agents, &task);
        report(
            &agents,
            worker.id,
            ProgramState::Blocked(swarm_term::BlockedKind::Permission),
            Some("approve Write"),
        );
        report(&agents, orchestrator.id, ProgramState::Idle, None);
        notices(&frames);

        report(&agents, worker.id, ProgramState::Idle, None);

        assert_eq!(
            texts(&notices(&frames)),
            [(NoticeKind::ReadyForReview, "Task")]
        );
    }

    #[test]
    fn the_last_of_the_orchestrator_and_the_workers_to_rest_gives_one_ready_for_review() {
        let (agents, task, frames) = agents_with_a_client();
        let (orchestrator, worker) = a_swarm(&agents, &task);
        report(&agents, worker.id, ProgramState::Working, None);
        report(&agents, orchestrator.id, ProgramState::Working, None);
        report(&agents, worker.id, ProgramState::Done, None);
        assert!(notices(&frames).is_empty(), "the orchestrator is busy");

        report(&agents, orchestrator.id, ProgramState::Idle, None);
        report(&agents, orchestrator.id, ProgramState::Done, None);

        assert_eq!(
            texts(&notices(&frames)),
            [(NoticeKind::ReadyForReview, "Task")]
        );
    }

    #[test]
    fn an_orchestrator_that_asked_for_a_decision_is_not_ready_until_it_rests_again() {
        let (agents, task, frames) = agents_with_a_client();
        let (orchestrator, worker) = a_swarm(&agents, &task);
        report(&agents, worker.id, ProgramState::Working, None);
        report(&agents, orchestrator.id, ProgramState::Working, None);
        agents.notify(orchestrator.id, "pick one");
        report(&agents, orchestrator.id, ProgramState::Idle, None);

        report(&agents, worker.id, ProgramState::Done, None);
        assert_eq!(
            texts(&notices(&frames)),
            [(NoticeKind::NeedsDecision, "pick one")]
        );

        report(&agents, orchestrator.id, ProgramState::Working, None);
        report(&agents, orchestrator.id, ProgramState::Idle, None);
        assert_eq!(
            texts(&notices(&frames)),
            [(NoticeKind::ReadyForReview, "Task")]
        );
    }

    #[test]
    fn a_worker_that_finishes_after_the_orchestrator_ended_gives_no_ready_for_review() {
        let (agents, task, frames) = agents_with_a_client();
        let (orchestrator, worker) = a_swarm(&agents, &task);
        report(&agents, worker.id, ProgramState::Working, None);
        report(&agents, orchestrator.id, ProgramState::Idle, None);
        agents.exit(orchestrator.id);
        crash(&agents, orchestrator.id, 0);
        notices(&frames);

        report(&agents, worker.id, ProgramState::Done, None);

        assert!(ready_texts(&notices(&frames)).is_empty());
    }

    #[test]
    fn a_status_change_during_a_close_gives_no_ready_for_review() {
        let (agents, task, frames) = agents_with_a_client();
        let (orchestrator, worker) = a_swarm(&agents, &task);
        report(&agents, worker.id, ProgramState::Done, None);
        assert!(agents.begin_close(task.id));

        report(&agents, orchestrator.id, ProgramState::Idle, None);

        assert!(notices(&frames).is_empty());
    }

    #[test]
    fn a_worker_that_ends_because_the_user_or_the_daemon_stopped_it_gives_no_ready_for_review() {
        type Ending = (&'static str, fn(&Agents, AgentId));
        let endings: [Ending; 2] = [
            ("the user stopped it", |agents, worker| {
                lock(&agents.live)
                    .get_mut(&worker)
                    .expect("live")
                    .stopped_by_user = true;
            }),
            ("the daemon stops", |agents, _| agents.begin_shutdown()),
        ];

        for (name, end) in endings {
            let (agents, task, frames) = agents_with_a_client();
            let (orchestrator, worker) = a_swarm(&agents, &task);
            report(&agents, worker.id, ProgramState::Working, None);
            report(&agents, orchestrator.id, ProgramState::Idle, None);
            end(&agents, worker.id);

            crash(&agents, worker.id, 0);

            assert!(ready_texts(&notices(&frames)).is_empty(), "{name}");
        }
    }

    /// A Start orchestrator of `project` that was registered and not started.
    fn register_start(agents: &Agents, project: ProjectId) -> AgentInfo {
        let plan = test_plan(AgentKind::ClaudeCode, AgentRole::StartOrchestrator);
        let place = Place {
            project,
            task: None,
            name: "start",
            worktree: Path::new("/repo"),
            branch: "main",
            ports: &[],
        };

        agents
            .register(&place, plan)
            .expect("register the start agent")
    }

    #[test]
    fn a_project_that_is_removed_takes_no_agent_and_no_terminal_of_its_start_tab_or_tasks() {
        use swarm_core::store::NewTask;

        let (agents, task) = agents_with_a_task();
        let (other_project, other_task) = {
            let store = lock(&agents.store);
            let project = store
                .add_project(Path::new("/other"), "other")
                .expect("other project");
            let task = store
                .add_task(&NewTask {
                    project: project.id,
                    name: "Other",
                    branch: "swarm/other",
                    base: "main",
                    pr_base: "main",
                    worktree: Path::new("/other/.worktrees/other"),
                    ports: &[],
                    branch_source: swarm_protocol::BranchSource::Derived,
                })
                .expect("other task");

            (project, task)
        };
        let key = start_key(task.project);
        let task_key = task.id.terminal_key();
        assert!(!agents.is_removing_key(Some(&key)));
        assert!(!agents.is_removing_key(Some(&task_key)));

        let removing = agents.begin_remove(task.project).expect("begun");

        assert!(agents.begin_remove(task.project).is_none(), "only once");
        assert!(agents.is_removing(task.project));
        assert!(agents.is_removing_key(Some(&key)));
        assert!(agents.is_removing_key(Some(&task_key)));
        assert!(!agents.is_removing_key(Some(&other_task.id.terminal_key())));
        assert!(!agents.is_removing_key(Some(&start_key(other_project.id))));
        assert!(!agents.is_removing_key(Some("task:404")));
        assert!(!agents.is_removing_key(Some("task:nope")));
        assert!(!agents.is_removing_key(None));
        let refused = register_in(&agents, &task, None).expect_err("refused");
        assert_eq!(refused.to_string(), "the project is being removed");

        drop(removing);

        assert!(!agents.is_removing(task.project));
        assert!(!agents.is_removing_key(Some(&key)));
        assert!(!agents.is_removing_key(Some(&task_key)));
        assert!(register_in(&agents, &task, None).is_ok());
    }

    /// Starts a registration and returns once its row is written. The caller holds the
    /// `live` lock, so the registration waits between its row and its live entry.
    fn registering_in(
        agents: &Arc<Agents>,
        task: &TaskInfo,
    ) -> thread::JoinHandle<Result<AgentInfo>> {
        let (shared, own) = (Arc::clone(agents), task.clone());
        let registering = thread::spawn(move || register_in(&shared, &own, None));

        while lock(&agents.store)
            .list_agents(task.id)
            .expect("list")
            .is_empty()
        {
            thread::park_timeout(Duration::from_millis(5));
        }

        registering
    }

    #[test]
    fn a_removal_that_begins_while_an_agent_registers_is_seen_by_the_registration() {
        let (agents, task) = agents_with_a_task();
        let held = lock(&agents.live);
        let registering = registering_in(&agents, &task);

        let _removing = agents.begin_remove(task.project).expect("begun");
        drop(held);
        let refused = registering.join().expect("thread").expect_err("refused");

        assert_eq!(refused.to_string(), "the project is being removed");
        assert!(lock(&agents.live).is_empty());
        assert!(
            lock(&agents.store)
                .list_agents(task.id)
                .expect("list")
                .is_empty(),
            "no row is left"
        );
    }

    #[test]
    fn a_close_that_begins_while_an_agent_registers_is_seen_by_the_registration() {
        let (agents, task) = agents_with_a_task();
        let held = lock(&agents.live);
        let registering = registering_in(&agents, &task);

        assert!(agents.begin_close(task.id));
        drop(held);
        let refused = registering.join().expect("thread").expect_err("refused");

        assert_eq!(refused.to_string(), "the task is closing");
        assert!(lock(&agents.live).is_empty());
        assert!(
            lock(&agents.store)
                .list_agents(task.id)
                .expect("list")
                .is_empty(),
            "no row is left"
        );
    }

    #[test]
    fn an_agent_registered_before_the_removal_does_not_start_after_it_began() {
        let (agents, task) = agents_with_a_task();
        let agent = register_in(&agents, &task, None).expect("register");
        let _removing = agents.begin_remove(task.project).expect("begun");
        let start = Start {
            agent: agent.id,
            task_name: task.name.clone(),
            env: Vec::new(),
            first_message: None,
            after_first_message: None,
        };

        let refused = agents.start(start).expect_err("refused");

        assert_eq!(refused.to_string(), "the project is being removed");
    }

    #[test]
    fn stopping_the_start_agent_leaves_the_agents_of_tasks_and_of_other_projects() {
        let (agents, task) = agents_with_a_task();
        let other = lock(&agents.store)
            .add_project(Path::new("/other"), "other")
            .expect("other project");
        let orchestrator = register_in(&agents, &task, None).expect("orchestrator");
        let start = register_start(&agents, task.project);
        let other_start = register_start(&agents, other.id);
        start_without_a_hub(&agents, start.id);
        assert!(agents.has_live_start_or_grill(task.project));

        let terminals = agents.stop_start_agents(task.project);

        assert_eq!(terminals, [TerminalId(99)], "its terminal is to be killed");
        assert!(agents.is_stopped(start.id), "it can start nothing new");
        assert!(!agents.is_stopped(orchestrator.id));
        assert!(!agents.is_stopped(other_start.id));
        assert!(agents.has_live_start_or_grill(other.id));
        assert!(agents.has_live(task.id));
    }

    #[test]
    fn a_start_agent_that_never_started_ends_stopped_when_its_project_is_removed() {
        let (agents, task) = agents_with_a_task();
        let start = register_start(&agents, task.project);

        let terminals = agents.stop_start_agents(task.project);

        assert!(terminals.is_empty());
        assert!(!agents.has_live_start_or_grill(task.project));
        let stored = lock(&agents.store)
            .agent(start.id)
            .expect("read")
            .expect("row");
        assert_eq!(stored.info.lifecycle, AgentLifecycle::Stopped);
    }

    #[test]
    fn a_start_agent_stopped_for_a_removal_ends_stopped_and_tells_nobody() {
        let (agents, task, frames) = agents_with_a_client();
        let start = register_start(&agents, task.project);
        start_without_a_hub(&agents, start.id);
        lock(&agents.live)
            .get_mut(&start.id)
            .expect("live")
            .session_confirmed = true;
        lock(&agents.live)
            .get_mut(&start.id)
            .expect("live")
            .session_id = Some("session".to_owned());
        agents.stop_start_agents(task.project);

        agents.exited(start.id, Some(&ExitStatus::Signal("SIGTERM".to_owned())));

        assert!(notices(&frames).is_empty(), "a stop on purpose is no news");
        let stored = lock(&agents.store)
            .agent(start.id)
            .expect("read")
            .expect("row");
        assert_eq!(
            stored.info.lifecycle,
            AgentLifecycle::Stopped,
            "the project is gone, so the session cannot resume"
        );
    }

    const HALF_AN_HOUR: Duration = Duration::from_mins(30);
    const JUST_UNDER: Duration = Duration::from_mins(29);
    const TWO_DAYS: Duration = Duration::from_hours(48);

    #[test]
    fn a_rest_is_over_when_the_limit_is_reached() {
        let start = Instant::now();
        let mut clock = RestClock::default();
        clock.observe(true, start);

        assert!(!clock.is_over(start + JUST_UNDER, 30));
        assert!(clock.is_over(start + HALF_AN_HOUR, 30));
    }

    #[test]
    fn a_limit_of_zero_minutes_never_ends_a_rest() {
        let start = Instant::now();
        let mut clock = RestClock::default();
        clock.observe(true, start);

        assert!(!clock.is_over(start + TWO_DAYS, 0));
    }

    #[test]
    fn another_status_resets_the_rest() {
        let start = Instant::now();
        let mut clock = RestClock::default();
        clock.observe(true, start);
        clock.observe(false, start + Duration::from_secs(60));
        clock.observe(true, start + Duration::from_secs(120));

        assert!(!clock.is_over(start + HALF_AN_HOUR, 30));
        assert!(clock.is_over(start + Duration::from_secs(120) + HALF_AN_HOUR, 30));
    }

    #[test]
    fn a_second_resting_status_keeps_the_first_time() {
        let start = Instant::now();
        let mut clock = RestClock::default();
        clock.observe(true, start);
        clock.observe(true, start + Duration::from_secs(600));

        assert!(clock.is_over(start + HALF_AN_HOUR, 30));
    }

    fn rest(agents: &Arc<Agents>, id: AgentId, state: ProgramState) {
        report(agents, id, state, None);
    }

    #[test]
    fn an_agent_that_rested_long_enough_is_stopped_as_the_users_stop_does() {
        let (agents, task) = agents_with_a_task();
        let agent = register_in(&agents, &task, None).expect("register");
        rest(&agents, agent.id, ProgramState::Idle);

        let stopped = agents.stop_idle(Instant::now() + HALF_AN_HOUR, 30, &HashSet::new());

        assert_eq!(stopped, vec![agent.id]);
        assert!(agents.is_stopped(agent.id), "the stop is the user's kind");
    }

    #[test]
    fn a_done_agent_is_stopped_after_idle_and_done_together_rested_long_enough() {
        let (agents, task) = agents_with_a_task();
        let agent = register_in(&agents, &task, None).expect("register");
        rest(&agents, agent.id, ProgramState::Idle);
        rest(&agents, agent.id, ProgramState::Done);

        let stopped = agents.stop_idle(Instant::now() + HALF_AN_HOUR, 30, &HashSet::new());

        assert_eq!(stopped, vec![agent.id]);
    }

    #[test]
    fn an_agent_that_rested_less_than_the_limit_keeps_running() {
        let (agents, task) = agents_with_a_task();
        let agent = register_in(&agents, &task, None).expect("register");
        rest(&agents, agent.id, ProgramState::Idle);

        let soon = Instant::now() + JUST_UNDER;

        assert!(agents.stop_idle(soon, 30, &HashSet::new()).is_empty());
        assert!(!agents.is_stopped(agent.id));
    }

    #[test]
    fn work_between_two_rests_restarts_the_clock() {
        let (agents, task) = agents_with_a_task();
        let agent = register_in(&agents, &task, None).expect("register");
        rest(&agents, agent.id, ProgramState::Idle);
        rest(&agents, agent.id, ProgramState::Working);

        assert!(
            agents
                .stop_idle(Instant::now() + HALF_AN_HOUR, 30, &HashSet::new())
                .is_empty(),
            "a working agent is not idle"
        );

        rest(&agents, agent.id, ProgramState::Idle);

        assert!(
            agents
                .stop_idle(Instant::now(), 30, &HashSet::new())
                .is_empty(),
            "the rest began again just now"
        );
    }

    #[test]
    fn zero_minutes_stops_no_agent() {
        let (agents, task) = agents_with_a_task();
        let agent = register_in(&agents, &task, None).expect("register");
        rest(&agents, agent.id, ProgramState::Idle);

        let much_later = Instant::now() + TWO_DAYS;

        assert!(agents.stop_idle(much_later, 0, &HashSet::new()).is_empty());
    }

    #[test]
    fn the_start_orchestrator_is_never_stopped_for_resting() {
        let (agents, task) = agents_with_a_task();
        let start = register_start(&agents, task.project);
        rest(&agents, start.id, ProgramState::Idle);

        let much_later = Instant::now() + TWO_DAYS;

        assert!(agents.stop_idle(much_later, 30, &HashSet::new()).is_empty());
    }

    #[test]
    fn an_agent_with_a_running_process_terminal_is_not_stopped_for_resting() {
        let (agents, task) = agents_with_a_task();
        let worker = register_worker(&agents, &task);
        rest(&agents, worker.id, ProgramState::Idle);
        let busy = HashSet::from([worker.id]);

        let stopped = agents.stop_idle(Instant::now() + HALF_AN_HOUR, 30, &busy);

        assert!(stopped.is_empty());
    }

    #[test]
    fn an_agent_that_shows_a_notice_is_not_resting() {
        let (agents, task) = agents_with_a_task();
        let agent = register_in(&agents, &task, None).expect("register");
        rest(&agents, agent.id, ProgramState::Idle);
        agents.notify(agent.id, "needs you");

        let stopped = agents.stop_idle(Instant::now() + HALF_AN_HOUR, 30, &HashSet::new());

        assert!(stopped.is_empty());
    }

    #[test]
    fn an_agent_that_stopped_for_resting_ends_resumable_when_its_session_is_confirmed() {
        let (agents, task, frames) = agents_with_a_client();
        let agent = register_in(&agents, &task, None).expect("register");
        start_without_a_hub(&agents, agent.id);
        {
            let mut live = lock(&agents.live);
            let entry = live.get_mut(&agent.id).expect("live");
            entry.session_confirmed = true;
            entry.session_id = Some("session".to_owned());
        }
        rest(&agents, agent.id, ProgramState::Idle);
        agents.stop_idle(Instant::now() + HALF_AN_HOUR, 30, &HashSet::new());

        agents.exited(agent.id, Some(&ExitStatus::Signal("SIGKILL".to_owned())));

        let stored = lock(&agents.store)
            .agent(agent.id)
            .expect("read")
            .expect("row");
        assert_eq!(stored.info.lifecycle, AgentLifecycle::Resumable);
        assert!(notices(&frames).is_empty(), "nobody hears of the stop");
    }

    fn plan_with_limits(role: AgentRole, per_task: u32, total: u32) -> Plan {
        Plan {
            max_agents_per_task: per_task,
            max_agents_total: total,
            ..test_plan(AgentKind::ClaudeCode, role)
        }
    }

    fn register_with(agents: &Agents, task: &TaskInfo, plan: Plan) -> Result<AgentInfo> {
        agents.register_asked_by(None, &Place::of_task(task), plan)
    }

    #[test]
    fn a_task_at_its_agent_limit_takes_no_more_agents() {
        let (agents, task) = agents_with_a_task();
        for _ in 0..2 {
            register_with(&agents, &task, plan_with_limits(AgentRole::Worker, 2, 16))
                .expect("under the limit");
        }

        let refused = register_with(&agents, &task, plan_with_limits(AgentRole::Worker, 2, 16))
            .expect_err("over the limit");

        assert_eq!(
            refused.to_string(),
            "the task has 2 agents running, the limit is 2 (Settings › Agents)"
        );
    }

    #[test]
    fn a_refused_agent_leaves_no_row_behind() {
        let (agents, task) = agents_with_a_task();
        register_with(&agents, &task, plan_with_limits(AgentRole::Worker, 1, 16))
            .expect("under the limit");

        register_with(&agents, &task, plan_with_limits(AgentRole::Worker, 1, 16))
            .expect_err("over the limit");

        let rows = lock(&agents.store).list_agents(task.id).expect("list");
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn all_tasks_together_are_held_to_the_total_limit() {
        let (agents, task) = agents_with_a_task();
        for _ in 0..3 {
            register_with(&agents, &task, plan_with_limits(AgentRole::Worker, 6, 3))
                .expect("under the limit");
        }

        let refused = register_with(&agents, &task, plan_with_limits(AgentRole::Worker, 6, 3))
            .expect_err("over the limit");

        assert_eq!(
            refused.to_string(),
            "3 agents are running, the limit is 3 (Settings › Agents)"
        );
    }

    #[test]
    fn the_start_orchestrator_counts_only_against_the_total() {
        let (agents, task) = agents_with_a_task();
        register_with(&agents, &task, plan_with_limits(AgentRole::Worker, 1, 16))
            .expect("under the limit");
        let place = Place {
            project: task.project,
            task: None,
            name: "start",
            worktree: Path::new("/repo"),
            branch: "main",
            ports: &[],
        };

        let start = agents.register(
            &place,
            plan_with_limits(AgentRole::StartOrchestrator, 1, 16),
        );
        let full = agents.register(&place, plan_with_limits(AgentRole::StartOrchestrator, 1, 1));

        assert!(start.is_ok(), "the per-task limit does not apply");
        assert_eq!(
            full.expect_err("total").to_string(),
            "2 agents are running, the limit is 1 (Settings › Agents)"
        );
    }

    #[test]
    fn an_agent_that_ended_frees_its_place() {
        let (agents, task) = agents_with_a_task();
        let first = register_with(&agents, &task, plan_with_limits(AgentRole::Worker, 1, 16))
            .expect("under the limit");
        agents.exited(first.id, None);

        let next = register_with(&agents, &task, plan_with_limits(AgentRole::Worker, 1, 16));

        assert!(next.is_ok());
    }

    #[test]
    fn settings_that_cannot_be_parsed_give_the_defaults() {
        let folder = crate::temp_folder::TempFolder::new("broken-settings");
        let file = folder.path().join("settings.toml");
        std::fs::write(&file, "[agents\nthis is not toml").expect("settings");
        let (agents, _, _) = agents_with_settings(Some(file));

        let settings = agents.settings();

        assert_eq!(settings, Settings::default());
        assert_eq!(
            agents.default_kind(),
            AgentKind::from(Settings::default().agents.orchestrator)
        );
    }

    #[test]
    fn a_settings_error_is_remembered_so_it_is_logged_once_and_forgotten_when_fixed() {
        let folder = crate::temp_folder::TempFolder::new("broken-settings-once");
        let file = folder.path().join("settings.toml");
        std::fs::write(&file, "[agents\nthis is not toml").expect("settings");
        let (agents, _, _) = agents_with_settings(Some(file.clone()));

        agents.settings();
        let first = lock(&agents.settings_error).clone();
        agents.settings();
        let second = lock(&agents.settings_error).clone();
        std::fs::write(&file, "").expect("fixed");
        agents.settings();
        let fixed = lock(&agents.settings_error).clone();

        assert!(first.is_some());
        assert_eq!(first, second);
        assert_eq!(fixed, None);
    }

    #[test]
    fn each_distinct_set_of_settings_warnings_is_logged_once() {
        let (agents, _, _) = agents_with_settings(None);
        let first = vec!["agents.skip_permissions: not a true/false value".to_owned()];
        let second = vec!["agents.max_agents_total: below 1".to_owned()];

        assert!(agents.note_warnings(&first));
        assert!(!agents.note_warnings(&first), "the same set is not new");
        assert!(agents.note_warnings(&second));
        assert!(!agents.note_warnings(&[]), "a clean file logs nothing");
        assert!(
            agents.note_warnings(&first),
            "a fault that came back is new"
        );
    }

    /// Settings that point both CLIs at a program that exists everywhere.
    fn settings_with_a_cli(folder: &crate::temp_folder::TempFolder) -> PathBuf {
        let file = folder.path().join("settings.toml");
        std::fs::write(
            &file,
            "[agents.claude_code]\ncommand = \"/bin/sh\"\n[agents.codex]\ncommand = \"/bin/sh\"\n",
        )
        .expect("settings");

        file
    }

    #[test]
    fn an_agent_that_is_stopping_cannot_be_resumed() {
        let (agents, task) = agents_with_a_task();
        let agent = register_in(&agents, &task, None).expect("register");
        start_without_a_hub(&agents, agent.id);
        agents.stop_all();

        let refused = agents.resume(agent.id).expect_err("refused");

        assert_eq!(refused.to_string(), "the agent is stopping");
    }

    /// A saved agent of `role` in `project` that waits to be resumed.
    fn add_resumable(agents: &Agents, project: ProjectId, role: AgentRole) -> AgentInfo {
        let store = lock(&agents.store);
        let mut info = store
            .add_agent(&NewAgent {
                story_writer: false,
                project,
                task: None,
                role,
                kind: AgentKind::ClaudeCode,
                model: "model",
                session_id: Some("old-session"),
                name: "old",
                worktree: Path::new("/repo"),
                branch: "main",
                ports: &[],
            })
            .expect("old agent");
        store.confirm_agent_session(info.id).expect("confirm");
        info.lifecycle = AgentLifecycle::Resumable;
        store.save_agent(&info).expect("save");

        info
    }

    #[test]
    fn a_resumed_start_orchestrator_is_refused_while_the_project_has_one() {
        let folder = crate::temp_folder::TempFolder::new("resume-start-twice");
        let (agents, task, _) = agents_with_settings(Some(settings_with_a_cli(&folder)));
        register_start(&agents, task.project);
        let old = add_resumable(&agents, task.project, AgentRole::StartOrchestrator);

        let refused = agents.resume(old.id).expect_err("refused");

        assert_eq!(refused.to_string(), "the Start orchestrator already runs");
    }

    #[test]
    fn a_resumed_start_orchestrator_is_refused_while_a_grill_agent_runs() {
        let folder = crate::temp_folder::TempFolder::new("resume-start-grill");
        let (agents, task, _) = agents_with_settings(Some(settings_with_a_cli(&folder)));
        let place = Place {
            project: task.project,
            task: None,
            name: "grill",
            worktree: Path::new("/repo"),
            branch: "main",
            ports: &[],
        };
        agents
            .register(&place, test_plan(AgentKind::ClaudeCode, AgentRole::Grill))
            .expect("grill agent");
        let old = add_resumable(&agents, task.project, AgentRole::StartOrchestrator);

        let refused = agents.resume(old.id).expect_err("refused");

        assert_eq!(
            refused.to_string(),
            "a grill agent runs: wait for it to end or stop it"
        );
    }

    #[test]
    fn a_resumed_grill_agent_is_refused_while_the_start_orchestrator_runs() {
        let folder = crate::temp_folder::TempFolder::new("resume-grill-start");
        let (agents, task, _) = agents_with_settings(Some(settings_with_a_cli(&folder)));
        register_start(&agents, task.project);
        let old = add_resumable(&agents, task.project, AgentRole::Grill);

        let refused = agents.resume(old.id).expect_err("refused");

        assert_eq!(refused.to_string(), "the Start orchestrator already runs");
    }

    fn post_unread(agents: &Agents, task: &TaskInfo, to: AgentId) {
        agents
            .messages
            .post(&NewMessage {
                project: task.project,
                task: Some(task.id),
                from: None,
                to,
                kind: MessageKind::Report,
                text: "unread",
                delivered: false,
            })
            .expect("post");
    }

    #[test]
    fn an_orchestrator_is_not_stopped_while_a_worker_of_its_task_runs() {
        let (agents, task) = agents_with_a_task();
        let (orchestrator, _worker) = a_swarm(&agents, &task);
        rest(&agents, orchestrator.id, ProgramState::Idle);

        let stopped = agents.stop_idle(Instant::now() + HALF_AN_HOUR, 30, &HashSet::new());

        assert!(stopped.is_empty(), "{stopped:?}");
    }

    #[test]
    fn an_orchestrator_is_stopped_once_its_workers_ended() {
        let (agents, task) = agents_with_a_task();
        let (orchestrator, worker) = a_swarm(&agents, &task);
        agents.update(worker.id, |live| {
            live.info.lifecycle = AgentLifecycle::Stopped;

            true
        });
        rest(&agents, orchestrator.id, ProgramState::Idle);

        let stopped = agents.stop_idle(Instant::now() + HALF_AN_HOUR, 30, &HashSet::new());

        assert_eq!(stopped, vec![orchestrator.id]);
    }

    #[test]
    fn an_agent_with_unread_messages_is_not_stopped_for_resting() {
        let (agents, task) = agents_with_a_task();
        let agent = register_in(&agents, &task, None).expect("register");
        rest(&agents, agent.id, ProgramState::Idle);
        post_unread(&agents, &task, agent.id);

        let stopped = agents.stop_idle(Instant::now() + HALF_AN_HOUR, 30, &HashSet::new());

        assert!(stopped.is_empty());
    }

    #[test]
    fn an_agent_whose_user_has_a_draft_is_not_stopped_for_resting() {
        let began = Instant::now();
        let mut agent = live(AgentKind::ClaudeCode, ProgramState::Idle);
        agent.rest.observe(true, began);
        agent.typing.draft_at = Some(began + JUST_UNDER + Duration::from_secs(30));
        let now = began + HALF_AN_HOUR;

        assert!(!agent.stops_when_idle(now, 30, &HashSet::new(), &HashSet::new()));
    }

    #[test]
    fn typing_into_an_agent_restarts_its_rest() {
        let (agents, task) = agents_with_a_task();
        let agent = register_in(&agents, &task, None).expect("register");
        start_without_a_hub(&agents, agent.id);
        rest(&agents, agent.id, ProgramState::Idle);
        let began = lock(&agents.live)[&agent.id].rest.since.expect("resting");
        sleep_for(SHORT);

        agents.app_input(TerminalId(99), &TerminalInput::Text("a".to_owned()));

        let stopped = agents.stop_idle(began + HALF_AN_HOUR, 30, &HashSet::new());
        assert!(stopped.is_empty(), "the user was just there");
    }
}
