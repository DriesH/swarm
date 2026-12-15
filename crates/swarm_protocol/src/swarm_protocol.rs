//! The socket protocol between `swarm-daemon` and the app, plus the app's client.
//!
//! A frame is a little-endian `u32` length followed by one postcard-encoded
//! [`Request`] (client → daemon) or [`Event`] (daemon → client). Terminal input and
//! output reuse the `swarm_term` types, tagged with a [`TerminalId`].
//!
//! No libghostty here: the app links this crate (ADR 0007).

use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use swarm_term::{Palette, Size, TerminalInput, TerminalOutput};

pub mod agent;
mod client;
pub mod creatures;
mod daemon_stop;
pub mod story;

pub use client::{
    Client, ClientError, CommentEvent, MessageEvent, PlanDraftEvent, PrEvent, ProjectConfigRead,
};
pub use daemon_stop::{Host, Signal, StopError, System, stop_daemon};

/// Bumped on every incompatible change; the daemon refuses other versions.
pub const VERSION: u32 = 35;

/// The most messages [`Request::ListMessages`] returns.
pub const MESSAGES_LISTED: usize = 500;

/// The most files one [`AgentChange`] lists.
pub const FILES_LISTED: usize = 500;

/// The longest comment body, in bytes. A quarter of a message, so the orchestrator can
/// pass a comment on with its header and quoted line.
pub const COMMENT_BYTES: usize = 16 << 10;

/// The most files one [`TaskDiff`] lists. Its totals still count every file.
pub const DIFF_FILES: usize = 1_000;

/// The most paths [`Event::TaskFiles`] lists.
pub const TASK_FILES_LISTED: usize = 20_000;

/// The most lines one [`FileDiff`] carries; the rest is left out and the file is
/// marked truncated.
pub const DIFF_LINES_PER_FILE: usize = 5_000;

/// The most lines one [`TaskDiff`] carries over all its files.
pub const DIFF_LINES: usize = 50_000;

/// Longer lines are cut to this many bytes, on a character boundary.
pub const DIFF_LINE_BYTES: usize = 1_000;

/// A file with more changed lines comes folded, see [`Fold::Large`].
pub const FOLD_LINES: u32 = 500;

/// The longest a push may run in the daemon, pre-push hooks included.
pub const PUSH_SECS: u64 = 600;

/// The longest one `gh` call may run in the daemon.
pub const GH_SECS: u64 = 60;

/// Guards against a corrupt length prefix allocating gigabytes.
const MAX_FRAME: usize = 256 << 20;

/// macOS limit for a unix socket path (`sun_path`), including the trailing NUL.
const MAX_SOCKET_PATH: usize = 104;

/// Stable for the daemon's lifetime and stored in its database.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TerminalId(pub u64);

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalKind {
    /// Opened by the user. Agents can never see it (ADR 0006).
    User,
    Process,
    Agent,
}

/// A terminal size in cells.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct GridSize {
    pub cols: u16,
    pub rows: u16,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct CreateTerminal {
    pub kind: TerminalKind,
    /// `None` runs the user's login shell.
    pub command: Option<Vec<String>>,
    pub cwd: Option<PathBuf>,
    pub size: Size,
    pub palette: Palette,
    /// Opaque key the app uses to find the terminal's task again after a restart.
    pub task: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ProjectId(pub u64);

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TaskId(pub u64);

impl TaskId {
    /// The `task` key of the terminals that belong to this task.
    pub fn terminal_key(self) -> String {
        format!("task:{}", self.0)
    }
}

/// A git repository the user added to Swarm.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ProjectInfo {
    pub id: ProjectId,
    /// The repository folder's name.
    pub name: String,
    /// The repository root.
    pub path: PathBuf,
    pub base_branch: String,
    /// Why `.swarm/config.toml` could not be read; defaults apply meanwhile.
    pub config_error: Option<String>,
    pub tasks: Vec<TaskInfo>,
    /// The project's Start orchestrator while it has not stopped.
    pub start: Option<AgentInfo>,
    /// The project's grill agent while it has not stopped.
    pub grill: Option<AgentInfo>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AgentId(pub u64);

/// Which CLI an agent runs.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentKind {
    ClaudeCode,
    Codex,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentRole {
    Orchestrator,
    Worker,
    /// Splits a request into tasks in the project root, then exits. Has no task.
    StartOrchestrator,
    /// Helps the user write the plan of a project. It has no task.
    Grill,
}

/// What an agent is doing, merged from OSC 7501, hooks and the process exit.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentStatus {
    Unknown,
    Idle,
    Working,
    Done,
    Blocked(swarm_term::BlockedKind),
    Error,
}

/// Whether the agent's process runs. Separate from [`AgentStatus`].
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentLifecycle {
    Starting,
    Running,
    /// Ended; it can start again from its session.
    Resumable,
    Stopped,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct AgentInfo {
    pub id: AgentId,
    pub project: ProjectId,
    /// `None` for a Start orchestrator.
    pub task: Option<TaskId>,
    pub role: AgentRole,
    pub kind: AgentKind,
    pub model: String,
    /// "orchestrator", "start" or the worker's name; unique within its task.
    pub name: String,
    /// Where it works: a worker worktree, the task worktree or the project root.
    pub worktree: PathBuf,
    pub branch: String,
    /// The agent's terminal while it runs.
    pub terminal: Option<TerminalId>,
    pub status: AgentStatus,
    /// The program's own status text, or an error reason.
    pub message: Option<String>,
    pub lifecycle: AgentLifecycle,
    /// Goes up with every change, so a client can drop a copy older than the one it has.
    pub revision: u64,
    /// Milliseconds since the Unix epoch.
    pub created_at: u64,
    /// When its process last started, in milliseconds since the Unix epoch. `None`
    /// before the first start.
    pub started_at: Option<u64>,
    /// When its process last ended, in milliseconds since the Unix epoch. `None` while
    /// it runs or before it starts.
    pub ended_at: Option<u64>,
    /// A worker that writes the task's review story.
    pub story_writer: bool,
}

impl AgentInfo {
    /// The agent is starting, or runs and works, waits on something or is not known yet.
    pub fn is_busy(&self) -> bool {
        match self.lifecycle {
            AgentLifecycle::Starting => true,
            AgentLifecycle::Running => matches!(
                self.status,
                AgentStatus::Unknown | AgentStatus::Working | AgentStatus::Blocked(_)
            ),
            AgentLifecycle::Resumable | AgentLifecycle::Stopped => false,
        }
    }
}

/// One task: its own branch and task worktree.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent facts of a task, not one state"
)]
pub struct TaskInfo {
    pub id: TaskId,
    pub project: ProjectId,
    pub name: String,
    pub branch: String,
    /// The branch it started from.
    pub base: String,
    pub worktree: PathBuf,
    /// Ports reserved for this task worktree, from `[worktrees] ports`.
    pub ports: Vec<u16>,
    /// The process terminal running the setup script, while it runs.
    pub setup_terminal: Option<TerminalId>,
    /// How the setup script ended, so a fast or failed setup is never missed.
    pub setup_exit: Option<swarm_term::ExitStatus>,
    pub agents: Vec<AgentInfo>,
    /// The Start orchestrator that made the task, if one did.
    pub created_by: Option<AgentId>,
    /// The task's orchestrator confirmed the brief it started with.
    pub briefed: bool,
    /// The [`TaskDiff::fingerprint`] of the Merged diff the user approved. The approval
    /// holds while the Merged diff still has this fingerprint.
    pub approved: Option<u64>,
    /// The Merged diff changed after the approval. Sticks until the next approval, so
    /// the approval no longer counts, whatever diff the app has loaded.
    pub approval_stale: bool,
    /// The task was closed: its agents stopped and its worktrees are gone. Sent once in
    /// a `TaskChanged`; closed tasks are never listed.
    pub closed: bool,
    /// The branch the pull request merges into: the branch the task started from when
    /// `origin` has it, else the project's base branch.
    pub pr_base: String,
    /// The pull request made from the task branch, once it exists.
    pub pull_request: Option<PrLink>,
    /// Close the task (as [`Request::CloseTask`] does) once its pull request is merged.
    pub close_after_merge: bool,
    pub branch_source: BranchSource,
}

/// How a task's branch was made.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BranchSource {
    /// `<branch prefix><slug of the name>`, maybe with a `-N` suffix. A rename renames it.
    #[default]
    Derived,
    /// A name the user typed. A rename keeps it.
    Custom,
    /// A branch that existed before the task. Swarm never renames or deletes it.
    Existing,
}

/// Where a new task's branch comes from.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum TaskBranch {
    /// Makes a new branch from `from` (`None`: the project's base branch). `name: None`
    /// makes `<branch prefix><slug of the task name>`.
    New {
        name: Option<String>,
        from: Option<String>,
    },
    /// Checks out a branch that already exists: a local branch, or a branch on `origin`
    /// with no local copy, which gets a local branch that tracks it.
    Existing {
        name: String,
        /// Switches the project folder to the base branch first when it has `name` checked out.
        switch_project_folder: bool,
    },
}

/// A branch a new task can continue.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ExistingBranch {
    /// The local name, or the name on `origin` for a branch with no local copy.
    pub name: String,
    pub remote_only: bool,
    /// The open task on this branch. Such a branch cannot be picked.
    pub task: Option<TaskId>,
    /// The worktree that has it checked out: the project folder or another worktree.
    pub checked_out: Option<PathBuf>,
    /// `checked_out` is the project folder.
    pub in_project_folder: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct TaskBranchList {
    /// Local branches newest commit first, then the branches only on `origin`, newest first.
    /// The base branch is left out.
    pub branches: Vec<ExistingBranch>,
    /// The project folder, as `checked_out` names it.
    pub project_folder: PathBuf,
    /// Files git tracks that have uncommitted changes in the project folder.
    pub project_folder_changes: u32,
    pub base_branch: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct CreateTask {
    pub project: ProjectId,
    pub name: String,
    pub branch: TaskBranch,
    pub run_setup: bool,
    /// Starts an orchestrator of this kind once setup is done; `None` starts none.
    pub orchestrator: Option<AgentKind>,
    /// Typed into the orchestrator once it reports that it is ready.
    pub first_message: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct TerminalInfo {
    pub id: TerminalId,
    pub kind: TerminalKind,
    pub task: Option<String>,
    /// The agent that started this process terminal.
    pub owner: Option<AgentId>,
    /// A label the owner gave, such as "dev server".
    pub name: Option<String>,
    /// Unused: a process terminal follows its tile. The daemon sends `None`.
    pub fixed_size: Option<GridSize>,
    pub title: Option<String>,
    pub cwd: Option<PathBuf>,
    /// `None` while the process runs.
    pub exit: Option<swarm_term::ExitStatus>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MessageId(pub u64);

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MessageKind {
    /// The first message of a worker or a task orchestrator.
    Brief,
    /// From the orchestrator to a worker after the brief.
    Task,
    Question,
    Report,
    /// From Swarm: a process terminal the recipient owns or oversees ended.
    TerminalExited,
    /// From Swarm: the user typed into a worker's terminal (ADR 0002).
    UserInput,
    /// From Swarm: a worker failed to start, or its process ended.
    WorkerStopped,
    /// From Swarm: the user's review comments, to the task orchestrator, which passes
    /// each one on to the worker it names.
    Comment,
    /// From Swarm: asks the task orchestrator for a pull request title and description,
    /// which it sends back with `swarm pr draft`.
    PrDraft,
    /// From Swarm: asks the grill agent to write the plan now and end.
    WritePlan,
    /// From Swarm: new work made the user's approval outdated, so the approval and the
    /// pull request draft are gone. The next approval asks for a new draft.
    ApprovalReset,
    /// From Swarm: every worker is done and the task has no current review story, so the
    /// orchestrator starts the story writer.
    Story,
}

impl MessageKind {
    /// The words people and agents read: "brief", "question", "user input".
    pub fn label(self) -> &'static str {
        match self {
            Self::Brief => "brief",
            Self::Task => "task",
            Self::Question => "question",
            Self::Report => "report",
            Self::TerminalExited => "terminal exited",
            Self::UserInput => "user input",
            Self::WorkerStopped => "worker stopped",
            Self::Comment => "comment",
            Self::PrDraft => "pr draft",
            Self::WritePlan => "write plan",
            Self::ApprovalReset => "approval reset",
            Self::Story => "story",
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct MessageInfo {
    pub id: MessageId,
    pub project: ProjectId,
    pub task: Option<TaskId>,
    /// `None` when Swarm itself sends it.
    pub from: Option<AgentId>,
    pub to: AgentId,
    pub kind: MessageKind,
    pub text: String,
    /// Milliseconds since the Unix epoch.
    pub sent_at: u64,
    /// When the recipient got it. `None` while it is in flight.
    pub delivered_at: Option<u64>,
}

/// What an agent changed in its worktree since it branched off: committed and
/// uncommitted work, untracked files included.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DiffStat {
    pub files: u32,
    pub additions: u32,
    pub deletions: u32,
}

/// One changed file of an agent. `path` is relative to the agent's worktree.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct FileStat {
    pub path: PathBuf,
    pub additions: u32,
    pub deletions: u32,
}

/// What one agent changed: the totals, and up to [`FILES_LISTED`] files, most changed
/// lines first.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct AgentChange {
    pub agent: AgentId,
    pub stat: DiffStat,
    pub files: Vec<FileStat>,
}

/// Where Review reads the changes of a task from.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReviewSource {
    /// The task worktree against the base branch, plus each worker with its own
    /// worktree that is not merged yet, against the commit it started from.
    Live,
    /// The commits of the task branch since it left the base branch: what the pull
    /// request would hold. Uncommitted work is left out.
    Merged,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileChange {
    Added,
    Modified,
    Deleted,
}

/// Why a file of a diff comes without its lines. [`Request::FileHunks`] loads them.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fold {
    /// The lock file of a package manager, like `Cargo.lock` or `pnpm-lock.yaml`.
    Lock,
    /// Marked `linguist-generated` in `.gitattributes`, minified, or a source map.
    Generated,
    /// More than [`FOLD_LINES`] changed lines.
    Large,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    Context,
    Added,
    Deleted,
    /// The line before has no line end (git's `\ No newline at end of file`). Its
    /// text is empty.
    NoNewline,
}

/// One line of a hunk, without the leading `+`, `-` or space and without the line end.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub text: String,
}

/// One `@@ -old_start,old_lines +new_start,new_lines @@ section` block.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct DiffHunk {
    pub old_start: u32,
    pub old_lines: u32,
    pub new_start: u32,
    pub new_lines: u32,
    /// The text git prints after the second `@@`, usually the enclosing function.
    pub section: String,
    pub lines: Vec<DiffLine>,
}

/// One changed file in Review.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    /// The worktree the file is in: the task worktree, or a worker's own worktree.
    pub worktree: PathBuf,
    /// Relative to `worktree`. A rename shows as a deleted and an added file.
    pub path: PathBuf,
    /// The agent whose `swarm commit` last touched the file, or the worker that owns
    /// the worktree. `None` when no agent commit touched it.
    pub agent: Option<AgentId>,
    pub change: FileChange,
    /// The old and new file mode (for example `0o100644` and `0o100755`) when the mode
    /// changed.
    pub mode_change: Option<(u32, u32)>,
    pub additions: u32,
    pub deletions: u32,
    pub binary: bool,
    pub hunks: Vec<DiffHunk>,
    /// Lines were left out because of [`DIFF_LINES_PER_FILE`] or [`DIFF_LINES`], or
    /// the whole file because it is too large to read. A file left out whole has no
    /// hunks and is not binary.
    pub truncated: bool,
    /// A hash of the whole change of the file, also of lines left out. Equal digests
    /// mean equal changes.
    pub digest: u64,
    /// Set when the file comes without its lines: `hunks` is empty, and `additions`
    /// and `deletions` still count every line. Kept in a [`Event::FileHunks`] answer.
    pub fold: Option<Fold>,
}

/// The lines of a file on each side of a diff, see [`Event::FileTexts`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FileTexts {
    pub old: Option<Vec<String>>,
    pub new: Option<Vec<String>>,
}

/// The changes of a task from one [`ReviewSource`].
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct TaskDiff {
    pub task: TaskId,
    pub source: ReviewSource,
    /// A hash of every changed line, file mode and blob, also of lines left out by
    /// the caps. Equal fingerprints mean equal changes. Stable across daemon restarts.
    pub fingerprint: u64,
    /// The commit at HEAD of the task worktree when the diff was read.
    pub head: String,
    /// Totals over every changed file, also files past [`DIFF_FILES`].
    pub stat: DiffStat,
    /// Up to [`DIFF_FILES`] files, sorted by worktree, then path.
    pub files: Vec<FileDiff>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CommentId(pub u64);

/// The side of a diff a line is on: the base version, or the changed version.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiffSide {
    Old,
    New,
}

/// Where a comment sits: a line found by its text, not its number, so it follows the
/// code while agents edit around it.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct LineAnchor {
    /// The worktree of the [`FileDiff`] the comment was made on.
    pub worktree: PathBuf,
    /// Relative to `worktree`.
    pub path: PathBuf,
    pub side: DiffSide,
    /// 1-based line number on `side`. The daemon moves it when the text moves.
    pub line: u32,
    /// The text of the line, as in [`DiffLine::text`].
    pub text: String,
    /// The lines just before and after, used to pick between equal lines.
    pub before: Option<String>,
    pub after: Option<String>,
}

/// What a review comment is about.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum CommentAnchor {
    /// A line of the diff.
    Line(LineAnchor),
    /// A step of the task's review story, or the story itself.
    Step(StepAnchor),
}

impl CommentAnchor {
    /// The line anchor, `None` for a step anchor.
    pub fn line(&self) -> Option<&LineAnchor> {
        match self {
            Self::Line(anchor) => Some(anchor),
            Self::Step(_) => None,
        }
    }

    /// The step anchor, `None` for a line anchor.
    pub fn step(&self) -> Option<&StepAnchor> {
        match self {
            Self::Line(_) => None,
            Self::Step(anchor) => Some(anchor),
        }
    }
}

/// A step of the review story, or the whole story when `step` is `None`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct StepAnchor {
    /// The step's id; `None` for the story itself.
    pub step: Option<String>,
    /// The step's title, or the story's title.
    pub title: String,
    /// The code the comment is about: the finding's code when it has any, else the
    /// step's code.
    pub code: Vec<story::CodeRef>,
    /// The finding this comment raises.
    pub finding: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommentState {
    /// Made on Merged and waiting for [`Request::SendComments`].
    Pending,
    /// Sent to the task orchestrator.
    Sent,
    /// The user marked the thread done. Only a thread's first comment is resolved.
    Resolved,
}

/// A review comment by the user. A reply has a `parent` and the parent's anchor.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ReviewComment {
    pub id: CommentId,
    pub task: TaskId,
    pub parent: Option<CommentId>,
    /// The source it was made on. Live comments are sent at once; Merged ones wait.
    pub source: ReviewSource,
    pub anchor: CommentAnchor,
    pub body: String,
    pub state: CommentState,
    /// The worker it was meant for when sent: the agent that owns the file. `None`
    /// before it is sent, or when no worker owns the file and the orchestrator has it.
    pub to: Option<AgentId>,
    /// The anchored line is gone from the file; `anchor.line` is where it last was.
    pub outdated: bool,
    /// Milliseconds since the Unix epoch.
    pub created_at: u64,
    pub sent_at: Option<u64>,
    /// When the message carrying it reached the orchestrator's terminal. `None` while
    /// it waits.
    pub delivered_at: Option<u64>,
}

/// A new comment. `parent` makes it a reply, which takes the parent's anchor.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct NewComment {
    pub task: TaskId,
    pub parent: Option<CommentId>,
    pub source: ReviewSource,
    pub anchor: CommentAnchor,
    pub body: String,
}

/// GitHub setup of a project: the `gh` CLI, its sign-in and the `origin` remote.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct GithubStatus {
    /// The `gh` the daemon uses, `None` when it is not installed.
    pub gh: Option<PathBuf>,
    pub gh_version: Option<String>,
    /// `gh auth status` for github.com succeeded.
    pub signed_in: bool,
    /// `owner/name` when `origin` is on github.com. Pull request features only show
    /// when this is set.
    pub repository: Option<String>,
    /// The command that installs `gh` (Homebrew when it exists, else the official
    /// release into Swarm's own bin folder). The app runs it in a user terminal.
    pub install: Vec<String>,
    /// The command that signs `gh` in to github.com in the browser. The app runs it in a
    /// user terminal.
    pub sign_in: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckState {
    Waiting,
    Running,
    Passed,
    Failed,
    /// Not run, because an earlier check failed.
    Skipped,
    /// Its terminal was closed or the run was replaced before it ended.
    Stopped,
}

/// One command of the project's `[checks] before_pr`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct LocalCheck {
    pub command: String,
    pub state: CheckState,
    /// The process terminal it runs in. It stays after a failure so its output can be
    /// read.
    pub terminal: Option<TerminalId>,
    pub exit: Option<swarm_term::ExitStatus>,
    pub duration_ms: Option<u64>,
}

/// One run of the local checks in the task worktree, one command after the other.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ChecksRun {
    pub task: TaskId,
    /// HEAD of the task worktree when the run started. A newer commit makes the result
    /// stale.
    pub commit: String,
    /// The task worktree had no uncommitted changes and the same HEAD when the run
    /// started and when it ended, so the checks tested exactly `commit`. Only a clean
    /// run can let a pull request through.
    pub clean: bool,
    /// `[checks] required`: a pull request needs every check passed on its commit.
    pub required: bool,
    pub checks: Vec<LocalCheck>,
    /// The pre-push hook git runs on push, by its tool when known ("husky",
    /// "lefthook", "pre-push"). Shown only; Swarm does not run it itself.
    pub pre_push_hook: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PrDraft {
    pub title: String,
    pub body: String,
}

/// What the user did to one file of a task in Review. A mark counts while the file still
/// has the digest it had then.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ReviewMark {
    pub worktree: PathBuf,
    pub path: PathBuf,
    /// The [`FileDiff::digest`] when the user marked the file viewed.
    pub viewed: Option<u64>,
    /// The digest when the user folded the file.
    pub folded: Option<u64>,
}

/// The most rows of one [`StoryBlock`].
pub const STORY_BLOCK_ROWS: usize = 2_000;

/// A task's review story as Review shows it: the posted story and the code of each step
/// at the story's commit.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct StoryView {
    pub task: TaskId,
    /// The commit the story was posted at.
    pub commit: String,
    /// The Merged head the code of the steps is shown at. Equals `commit` while the story
    /// is current.
    pub head: String,
    /// The Merged fingerprint the story was checked against; equal to the current one
    /// while the story is current.
    pub fingerprint: u64,
    /// The story JSON as posted; parse it with `swarm_protocol::story::Story`.
    pub json: String,
    pub posted_at: u64,
    /// One per step of the story, in story order (flows, then steps).
    pub steps: Vec<StoryStepCode>,
    /// Changed lines of the Merged diff at `head` that no step and no `other` entry covers.
    pub not_in_story: Vec<NotInStory>,
    /// The code of each finding at `head`, in story order.
    pub findings: Vec<FindingCode>,
    /// The steps the user marked reviewed, with the digest of their code at that time.
    pub marks: Vec<StoryMark>,
    /// The findings the user marked as not an issue.
    pub dismissed: Vec<String>,
}

/// The code of one story step.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct StoryStepCode {
    pub id: String,
    /// Changes when the code of any of the step's blocks changes.
    pub digest: u64,
    /// Any block holds an added or deleted line, or is a binary, mode or deleted-file change.
    pub changed: bool,
    /// A line of the step's code changed since the story's commit, or its file was
    /// deleted. The blocks show the code near where it was.
    pub stale: bool,
    /// One per code ref of the step, in its order.
    pub blocks: Vec<StoryBlock>,
}

/// The code refs of one story finding, mapped to the Merged head.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct FindingCode {
    pub id: String,
    /// The finding's refs, in their order. A stale ref keeps its best-effort range.
    pub code: Vec<story::CodeRef>,
}

/// Changed lines of one file that the story leaves out.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct NotInStory {
    pub path: String,
    /// Inclusive new-side line ranges. Empty means the whole file.
    pub lines: Vec<(u32, u32)>,
}

/// The code one code ref of a step points at.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct StoryBlock {
    pub path: String,
    pub lines: Option<(u32, u32)>,
    /// `None` when the file did not change in the task.
    pub change: Option<FileChange>,
    pub binary: bool,
    pub mode_change: Option<(u32, u32)>,
    /// The rows to show. A block with `lines` is one hunk of the rows in that range, the
    /// deleted lines next to them included.
    pub hunks: Vec<DiffHunk>,
    /// The rows were cut at [`STORY_BLOCK_ROWS`].
    pub truncated: bool,
}

/// A step the user marked reviewed.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct StoryMark {
    pub step: String,
    pub digest: u64,
}

/// A pull request made from a task branch.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PrLink {
    pub number: u64,
    pub url: String,
    /// The commit Swarm last pushed to it. Merging only merges this commit.
    pub head: String,
}

/// What the pull request panel needs from the daemon for one task.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PrPanel {
    /// `[checks] before_pr` as configured now. Empty means no local checks.
    pub commands: Vec<String>,
    /// `[checks] required`.
    pub required: bool,
    /// The pre-push hook git runs on push, as in [`ChecksRun::pre_push_hook`].
    pub pre_push_hook: Option<String>,
    /// The latest run, if any. It does not survive a daemon restart.
    pub run: Option<ChecksRun>,
    /// The latest draft from the orchestrator, if any.
    pub draft: Option<PrDraft>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeMethod {
    Squash,
    Merge,
    Rebase,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrState {
    Open,
    Merged,
    Closed,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum GithubCheckState {
    Queued,
    Running,
    Passed,
    Failed,
    Skipped,
    Cancelled,
}

/// One check run or status on the pull request's head commit, as GitHub reports it.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct GithubCheck {
    pub name: String,
    pub state: GithubCheckState,
    pub duration_secs: Option<u32>,
    pub url: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewState {
    Requested,
    Approved,
    ChangesRequested,
    Commented,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Reviewer {
    /// The GitHub login, without `@`.
    pub login: String,
    pub state: ReviewState,
}

/// Whether GitHub can merge the pull request, from its `mergeable` and
/// `mergeStateStatus`.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeState {
    /// Mergeable with passing checks.
    Clean,
    /// Mergeable, but a commit status is not passing.
    Unstable,
    /// Mergeable, with pre-receive hooks.
    HasHooks,
    /// The branch has merge conflicts.
    Conflicts,
    /// The base branch moved on.
    Behind,
    /// A rule stops the merge, like a missing review.
    Blocked,
    /// GitHub is still working it out, or the pull request is a draft.
    Unknown,
}

/// The pull request as GitHub reports it now.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PullRequest {
    pub number: u64,
    pub url: String,
    pub title: String,
    pub state: PrState,
    pub draft: bool,
    pub checks: Vec<GithubCheck>,
    pub reviewers: Vec<Reviewer>,
    /// GitHub would merge it now: no conflicts, required checks and reviews passed.
    pub mergeable: bool,
    pub merge_state: MergeState,
    /// Milliseconds since the Unix epoch.
    pub read_at: u64,
}

/// One limit of a subscription, like Claude's 5-hour window.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct UsageWindow {
    /// Short, like `5h`, `7d` or `30d`.
    pub label: String,
    /// 0 to 100, rounded.
    pub used_percent: u8,
    /// Unix seconds.
    pub resets_at: Option<u64>,
    /// How long the window lasts, so the start is `resets_at - length_secs`.
    pub length_secs: Option<u64>,
}

/// Why the last usage read failed.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum UsageProblem {
    /// The CLI is not installed.
    NotInstalled,
    NotLoggedIn,
    Failed(String),
}

/// The usage of one CLI's subscription. A failed read keeps the last good windows.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct SubscriptionUsage {
    /// Shortest window first.
    pub windows: Vec<UsageWindow>,
    /// The plan name of the subscription, like `max` or `plus`.
    pub plan: Option<String>,
    /// When `windows` was read, in Unix seconds. `None` before the first read.
    pub read_at: Option<u64>,
    pub problem: Option<UsageProblem>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct Usage {
    pub claude: SubscriptionUsage,
    pub codex: SubscriptionUsage,
}

/// Why the user should look at a task now.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NoticeKind {
    /// The task orchestrator asked for a decision with `swarm notify`.
    NeedsDecision,
    /// An agent shows a permission or question prompt.
    Prompt,
    /// Every worker of the task is done and the orchestrator is idle.
    ReadyForReview,
    /// An agent failed or its process ended with an error.
    Broke,
}

/// A moment the app may turn into a system notification.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub kind: NoticeKind,
    pub project: ProjectId,
    /// `None` for a Start orchestrator.
    pub task: Option<TaskId>,
    pub agent: AgentId,
    /// Short, like the prompt's question or the orchestrator's reason.
    pub text: String,
    /// Milliseconds since the Unix epoch.
    pub at: u64,
}

/// The parts of a project's `.swarm/config.toml` that Settings › Projects edits.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct ProjectConfigFields {
    /// `None` uses the repository's default branch.
    pub base_branch: Option<String>,
    /// Relative to the repository root.
    pub worktree_folder: String,
    /// Like `"5170-5199"`, both ends included. Empty when no ports are reserved.
    pub port_range: String,
    pub ports_per_worktree: u16,
    /// Files copied from the repository root into each task worktree.
    pub copy: Vec<String>,
    pub setup: String,
    pub teardown: String,
    /// Commands that run before a pull request.
    pub checks: Vec<String>,
    pub checks_required: bool,
}

/// Where a prompt comes from. A later layer wins: built in, then the user's, then the
/// project's.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptLayer {
    BuiltIn,
    User,
    Project,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PromptInfo {
    /// The file name without `.md`, like `orchestrator`.
    pub name: String,
    /// The layer the agents get.
    pub layer: PromptLayer,
    /// The user's copy in `~/.config/swarm/prompts/`, whether it exists or not.
    pub user_path: PathBuf,
    /// The project's copy in `.swarm/prompts/`, when it exists.
    pub project_path: Option<PathBuf>,
}

/// How one tool of the system check stands.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolState {
    Ready,
    Missing,
    /// Installed, but not signed in.
    SignedOut,
    /// The check itself failed; `detail` says why.
    Failed,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ToolCheck {
    pub state: ToolState,
    pub version: Option<String>,
    /// A short reason, like the error of a failed check.
    pub detail: Option<String>,
    /// The command that fixes it, run in a user terminal. Empty when nothing can run.
    pub fix: Vec<String>,
}

/// The tools Swarm needs and does not ship, as the daemon finds them.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SystemCheck {
    pub git: ToolCheck,
    pub claude: ToolCheck,
    pub codex: ToolCheck,
    pub gh: ToolCheck,
    /// `gh` signed in to github.com.
    pub github_account: ToolCheck,
}

/// Counts for the easter eggs: `swarm buzz` and the queen bee.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SwarmStats {
    pub running_agents: u32,
    pub open_tasks: u32,
    /// Pull requests merged through Swarm, ever.
    pub merged_prs: u64,
    /// When the 100th of them merged, in milliseconds since the Unix epoch.
    pub hundredth_merge_at: Option<u64>,
}

/// A creature of the Field guide that the user caught at least once.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Catch {
    /// The slug of the creature, from [`creatures::CREATURES`].
    pub creature: String,
    /// In milliseconds since the Unix epoch.
    pub first_caught_at: u64,
    /// How many times it was caught.
    pub count: u32,
}

/// What closing a task would throw away, so the app can ask first.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct CloseCheck {
    /// Agents of the task whose process runs.
    pub running_agents: u32,
    /// The user's own terminals in the task. Closing stops them.
    pub user_terminals: u32,
    /// Files with changes that are not committed, in the task worktree and in workers'
    /// own worktrees. Closing deletes them.
    pub uncommitted_files: u32,
    /// Names of workers with their own worktree whose commits are not merged into the
    /// task branch. Their branches stay.
    pub unmerged_workers: Vec<String>,
    /// The task branch and workers' own branches that are merged into the base branch.
    /// Closing deletes them; every other branch stays.
    pub merged_branches: Vec<String>,
}

/// A step of closing a task, in the order the daemon runs them.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CloseStep {
    StoppingAgents,
    RemovingWorktrees,
    /// Only when a merged branch goes.
    DeletingBranch,
}

/// Why a close of a task stopped. The text is what the user reads.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CloseFailure {
    /// Closing would lose more than the check the user saw showed.
    #[error("more would be lost than shown; check again")]
    WouldLoseMore,
    #[error("{0}")]
    Other(String),
}

/// What closing one open task of a project would throw away.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct TaskCloseCheck {
    pub task: TaskId,
    pub name: String,
    pub check: CloseCheck,
}

/// What removing a project would throw away: the close check of each open task.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct RemoveCheck {
    pub tasks: Vec<TaskCloseCheck>,
}

/// A plan not sent yet, and the template a new plan starts from.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct PlanDraft {
    /// The saved draft; `None` when there is none.
    pub text: Option<String>,
    /// The project's plan template.
    pub template: String,
}

/// Matches a reply to its request, so a late reply never answers a newer call.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CallId(pub u32);

/// Client → daemon. `Hello` must stay the first variant with the same fields in every
/// version: it is the only message both sides can read after a version change.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum Request {
    Hello {
        version: u32,
    },
    List {
        call: CallId,
    },
    /// Answered with [`Event::Created`]; the client is attached to the new terminal.
    Create {
        call: CallId,
        terminal: CreateTerminal,
    },
    /// Answered with a snapshot holding up to `history` scrollback lines, then the
    /// output stream until [`Request::Detach`] or disconnect.
    Attach {
        id: TerminalId,
        history: u32,
    },
    Detach {
        id: TerminalId,
    },
    Input {
        id: TerminalId,
        input: TerminalInput,
    },
    /// Answered with [`Event::Projects`].
    ListProjects {
        call: CallId,
    },
    /// `path` may be any folder inside a git repository. Answered with
    /// [`Event::ProjectAdded`]; adding a project twice returns the existing one.
    AddProject {
        call: CallId,
        path: PathBuf,
    },
    /// Answered with [`Event::RemoveCheck`].
    CheckRemoveProject {
        call: CallId,
        project: ProjectId,
    },
    /// Closes every open task as [`Request::CloseTask`] does, stops the Start
    /// orchestrator and removes the project from the store. The files in the project
    /// root stay. Refused when a task is open that `confirmed` does not list, or when a
    /// task would lose more than its check showed. Answered with [`Event::Done`].
    RemoveProject {
        call: CallId,
        project: ProjectId,
        confirmed: RemoveCheck,
    },
    /// Creates the task branch and task worktree, copies files, reserves ports and
    /// starts the setup script in a process terminal. Answered with [`Event::TaskCreated`].
    CreateTask {
        call: CallId,
        task: CreateTask,
    },
    /// Starts the project's Start orchestrator in the project root, or returns the
    /// one that runs. Answered with [`Event::AgentStarted`].
    StartOrchestrator {
        call: CallId,
        project: ProjectId,
        /// `None` uses the default from the settings.
        kind: Option<AgentKind>,
        /// With a plan, the daemon pastes it as the first message once the agent is
        /// ready and stores it as the agent's brief. The project's plan draft goes once
        /// the plan was typed in. Refused while a Start orchestrator already runs.
        plan: Option<String>,
    },
    /// Starts the project's grill agent with the idea as its first message. Refused
    /// while the Start orchestrator or a grill agent runs. Answered with
    /// [`Event::AgentStarted`].
    StartGrill {
        call: CallId,
        project: ProjectId,
        /// `None` uses the default from the settings.
        kind: Option<AgentKind>,
        idea: String,
    },
    /// Asks the grill agent to write the plan and end. Answered with [`Event::Done`].
    FinishGrill {
        call: CallId,
        project: ProjectId,
    },
    /// Stops the grill agent. The plan draft stays. Answered with [`Event::Done`].
    StopGrill {
        call: CallId,
        project: ProjectId,
    },
    /// Starts a `Resumable` agent again in its worktree with its saved session, without
    /// a new first message. Refused for any other agent and past the agent limits.
    /// Answered with [`Event::AgentStarted`].
    ResumeAgent {
        call: CallId,
        agent: AgentId,
    },
    /// Answered with [`Event::PlanDraft`].
    PlanDraft {
        call: CallId,
        project: ProjectId,
    },
    /// Stores the project's plan draft; `None` clears it. Answered with [`Event::Done`].
    SavePlanDraft {
        call: CallId,
        project: ProjectId,
        text: Option<String>,
    },
    /// The newest messages of a task, or of a project's Start orchestrator when `task`
    /// is `None`. Answered with [`Event::Messages`].
    ListMessages {
        call: CallId,
        project: ProjectId,
        task: Option<TaskId>,
    },
    /// Answered with [`Event::AgentChanges`].
    AgentChanges {
        call: CallId,
        agents: Vec<AgentId>,
    },
    /// Answered with [`Event::TaskDiff`]. With `known` set to the fingerprint the
    /// client already has, an unchanged diff is answered with `diff: None`.
    TaskDiff {
        call: CallId,
        task: TaskId,
        source: ReviewSource,
        known: Option<u64>,
    },
    /// The files in the task worktree. Answered with [`Event::TaskFiles`].
    TaskFiles {
        call: CallId,
        task: TaskId,
    },
    /// The lines of one file of the diff, folded or not, under the same caps as a
    /// [`TaskDiff`]. Answered with [`Event::FileHunks`].
    FileHunks {
        call: CallId,
        task: TaskId,
        source: ReviewSource,
        worktree: PathBuf,
        path: PathBuf,
    },
    /// Approves the Merged diff with this fingerprint. Refused when the Merged diff
    /// changed since, or while comments of the task are pending. Answered with [`Event::TaskChanged`] to every client, then
    /// [`Event::Done`].
    ApproveTask {
        call: CallId,
        task: TaskId,
        fingerprint: u64,
    },
    /// Answered with [`Event::CloseCheck`].
    CheckClose {
        call: CallId,
        task: TaskId,
    },
    /// The last known subscription usage. Answered with [`Event::Usage`].
    Usage {
        call: CallId,
    },
    /// Checks the tools Swarm needs again. Answered with [`Event::SystemCheck`].
    SystemCheck {
        call: CallId,
    },
    /// Answered with [`Event::Stats`].
    Stats {
        call: CallId,
    },
    /// The creatures the user caught. Answered with [`Event::Catches`].
    Catches {
        call: CallId,
    },
    /// Records a catch of the creature with this slug. Refused for a slug that is not in
    /// the list. Answered with [`Event::CatchRecorded`].
    RecordCatch {
        call: CallId,
        creature: String,
    },
    /// When the creatures of the last 24 hours came. Answered with [`Event::Visits`].
    Visits {
        call: CallId,
    },
    /// Records that a creature came at `at`, in milliseconds since the Unix epoch.
    /// Answered with [`Event::Done`].
    RecordVisit {
        call: CallId,
        at: u64,
    },
    /// Stops every running agent of every project, as the user's choice: an agent
    /// with a session becomes `Resumable`, and no orchestrator is told. Answered with
    /// [`Event::Done`].
    StopAgents {
        call: CallId,
    },
    /// The task's comments, oldest first, with each anchor checked against the files
    /// as they are now. Answered with [`Event::Comments`].
    ListComments {
        call: CallId,
        task: TaskId,
    },
    /// Adds a comment. On Live it goes to the task orchestrator at once as a `Comment`
    /// message; on Merged it waits as `Pending`. A reply follows its parent: it waits
    /// while the parent waits, else it is sent at once. Answered with
    /// [`Event::CommentChanged`] to every client, then [`Event::Done`].
    AddComment {
        call: CallId,
        comment: NewComment,
    },
    /// Deletes a `Pending` comment and its replies. Answered with
    /// [`Event::CommentDeleted`] to every client, then [`Event::Done`].
    DeleteComment {
        call: CallId,
        id: CommentId,
    },
    /// Marks a sent thread resolved, or sent again. Answered with
    /// [`Event::CommentChanged`] to every client, then [`Event::Done`].
    ResolveComment {
        call: CallId,
        id: CommentId,
        resolved: bool,
    },
    /// Sends every `Pending` comment of the task to its orchestrator in `Comment`
    /// messages of at most 64 KiB each. Refused when none waits, when the orchestrator
    /// is stopped, or when the task has no orchestrator. Answered with a [`Event::CommentChanged`] per
    /// comment to every client, then [`Event::Done`].
    SendComments {
        call: CallId,
        task: TaskId,
    },
    /// Answered with [`Event::GithubStatus`].
    GithubStatus {
        call: CallId,
        project: ProjectId,
    },
    /// The project's local branches, newest commit first. Answered with
    /// [`Event::Branches`].
    ListBranches {
        call: CallId,
        project: ProjectId,
    },
    /// Answered with [`Event::TaskBranches`].
    TaskBranches {
        call: CallId,
        project: ProjectId,
    },
    /// The project's `.swarm/config.toml` as it is on disk now. Answered with
    /// [`Event::ProjectConfig`].
    ProjectConfig {
        call: CallId,
        project: ProjectId,
    },
    /// Writes into `.swarm/config.toml` only the fields that differ from `base`, keeping
    /// its comments and the keys Swarm does not show, so a hand edit to another field
    /// stays. Refused when a field is invalid or the file does not parse. Answered with
    /// [`Event::Done`].
    SaveProjectConfig {
        call: CallId,
        project: ProjectId,
        /// The fields as the app loaded them.
        base: ProjectConfigFields,
        fields: ProjectConfigFields,
    },
    /// Every prompt with the layer the project's agents get; with no project, the layer
    /// outside any project. Answered with [`Event::Prompts`].
    Prompts {
        call: CallId,
        project: Option<ProjectId>,
    },
    /// Copies the built-in prompt to the user's prompts folder, unless a copy is there.
    /// Answered with [`Event::PromptFile`].
    CustomizePrompt {
        call: CallId,
        name: String,
    },
    /// Removes the user's copy of a prompt, so the built-in one applies again.
    /// Answered with [`Event::Done`].
    ResetPrompt {
        call: CallId,
        name: String,
    },
    /// Starts the project's local checks in the task worktree, one process terminal per
    /// command, replacing a run that is still going. Answered with [`Event::Done`];
    /// progress arrives as [`Event::ChecksChanged`].
    RunChecks {
        call: CallId,
        task: TaskId,
    },
    /// The configured checks, the latest run and the latest draft. Answered with
    /// [`Event::PrPanel`].
    PrPanel {
        call: CallId,
        task: TaskId,
    },
    /// Asks the task orchestrator for a pull request draft. Refused unless the task is
    /// approved and its orchestrator can take messages. Answered with [`Event::Done`];
    /// the draft arrives as [`Event::PrDraftChanged`].
    DraftPr {
        call: CallId,
        task: TaskId,
    },
    /// Reads HEAD of the task worktree once, then pushes exactly that commit to the task
    /// branch and opens the pull request into [`TaskInfo::pr_base`] with `gh`. Refused
    /// unless HEAD is the task branch, the Merged diff at that commit is approved, no
    /// comment is pending, and a clean checks run passed on that commit (when
    /// `[checks] required` is false, `skip_checks` allows failed or missing checks). An
    /// open pull request from the branch that Swarm did not record is taken over
    /// instead. An error carries the push or `gh` output. Answered with a `TaskChanged`
    /// to every client, then [`Event::Done`].
    CreatePr {
        call: CallId,
        task: TaskId,
        draft: PrDraft,
        as_draft: bool,
        close_after_merge: bool,
        skip_checks: bool,
    },
    /// Pushes new commits to the task's open pull request, under the same rules as
    /// [`Request::CreatePr`]. Answered with a `TaskChanged` to every client, then
    /// [`Event::Done`].
    UpdatePr {
        call: CallId,
        task: TaskId,
        skip_checks: bool,
    },
    /// Answered with [`Event::PrStatus`].
    PrStatus {
        call: CallId,
        task: TaskId,
    },
    /// Marks a draft pull request ready for review. Answered with [`Event::Done`].
    MarkPrReady {
        call: CallId,
        task: TaskId,
    },
    /// Merges the pull request on GitHub, but only when its head is still
    /// [`PrLink::head`], confirms the merge, and deletes the remote branch. With
    /// `close_after_merge`, the task then closes only when nothing would be lost: no
    /// uncommitted work and no local commit that is not in the pull request. A merge
    /// queue leaves the pull request open. Answered with a `TaskChanged` to every
    /// client, then [`Event::Done`].
    MergePr {
        call: CallId,
        task: TaskId,
        method: MergeMethod,
    },
    /// Answered with a `TaskChanged` to every client, then [`Event::Done`].
    SetCloseAfterMerge {
        call: CallId,
        task: TaskId,
        close: bool,
    },
    /// Stops the task's agents and all its terminals, runs the teardown script, and
    /// removes the task worktree and workers' own worktrees, uncommitted changes
    /// included. Branches merged into the base branch are deleted; the others stay. Once the agents stopped, the daemon checks again and
    /// refuses when closing would lose more than `confirmed`, the check the user saw.
    /// Answered with a `TaskChanged` with `closed: true` to every client, then
    /// [`Event::Done`].
    CloseTask {
        call: CallId,
        task: TaskId,
        confirmed: CloseCheck,
    },
    /// The files of the task the user marked viewed or folded in Review. Answered with
    /// [`Event::ReviewMarks`].
    ReviewMarks {
        call: CallId,
        task: TaskId,
    },
    /// Replaces the marks of the task with these. Answered with [`Event::Done`].
    SetReviewMarks {
        call: CallId,
        task: TaskId,
        marks: Vec<ReviewMark>,
    },
    /// The review story of the task with the code of each step. Answered with
    /// [`Event::TaskStory`].
    TaskStory {
        call: CallId,
        task: TaskId,
    },
    /// Sets or clears the reviewed check of a story step. `digest` is the
    /// [`StoryStepCode::digest`] the user saw. Answered with [`Event::Done`].
    SetStoryMark {
        call: CallId,
        task: TaskId,
        step: String,
        digest: u64,
        reviewed: bool,
    },
    /// Asks the orchestrator to start the story writer for a story that is out of date.
    /// Refused when stories are off, the task has no story, the story is current, or a
    /// story writer of the task works. Answered with [`Event::Done`].
    RefreshStory {
        call: CallId,
        task: TaskId,
    },
    /// Marks a story finding as not an issue, or clears the mark. Answered with
    /// [`Event::Done`].
    SetFindingDismissed {
        call: CallId,
        task: TaskId,
        finding: String,
        dismissed: bool,
    },
    /// The whole old and new text of one file of the diff, line by line, for syntax
    /// highlighting. Answered with [`Event::FileTexts`].
    FileTexts {
        call: CallId,
        task: TaskId,
        source: ReviewSource,
        worktree: PathBuf,
        path: PathBuf,
    },
    /// The answer to [`Event::Challenge`]; it must be the client's frame after `Hello`.
    Prove {
        nonce: String,
    },
}

/// Daemon → client. `Hello` stays first, as in [`Request`].
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// `version` and `pid` stay first: an older client reads them and ignores the rest.
    Hello {
        version: u32,
        pid: u32,
        /// The daemon's build version (the crate version), such as `1.1.0`.
        build: String,
    },
    Terminals {
        call: CallId,
        terminals: Vec<TerminalInfo>,
    },
    Created {
        call: CallId,
        id: TerminalId,
    },
    Output {
        id: TerminalId,
        output: TerminalOutput,
    },
    /// The terminal ended and the daemon forgot it; no more output follows.
    Closed {
        id: TerminalId,
    },
    /// `call` is set when the error answers a request, `id` when it is about a terminal.
    Error {
        call: Option<CallId>,
        id: Option<TerminalId>,
        message: String,
    },
    Projects {
        call: CallId,
        projects: Vec<ProjectInfo>,
    },
    ProjectAdded {
        call: CallId,
        project: ProjectInfo,
    },
    TaskCreated {
        call: CallId,
        task: TaskInfo,
    },
    /// Sent to every client whenever an agent is added, starts, ends or changes status.
    AgentChanged {
        agent: AgentInfo,
    },
    AgentStarted {
        call: CallId,
        agent: AgentInfo,
    },
    /// Sent to every client when a task is added (also by an agent) or changes.
    TaskChanged {
        task: TaskInfo,
    },
    /// Sent to every client when an agent starts a process terminal or resizes it.
    TerminalChanged {
        terminal: TerminalInfo,
    },
    /// Sent to every client for each message between agents.
    MessageSent {
        message: MessageInfo,
    },
    /// Up to [`MESSAGES_LISTED`] messages, oldest first.
    Messages {
        call: CallId,
        messages: Vec<MessageInfo>,
    },
    /// Sent to every client when recipients got messages.
    MessagesDelivered {
        ids: Vec<MessageId>,
        delivered_at: u64,
    },
    /// One entry per asked agent whose worktree could be read.
    AgentChanges {
        call: CallId,
        changes: Vec<AgentChange>,
    },
    /// `None` when the diff still has the fingerprint the request named.
    TaskDiff {
        call: CallId,
        diff: Option<TaskDiff>,
    },
    /// Paths relative to the task worktree, sorted: tracked files and untracked files
    /// that git does not ignore. Cut at [`TASK_FILES_LISTED`]; `omitted` counts the paths
    /// cut, zero when none.
    TaskFiles {
        call: CallId,
        files: Vec<String>,
        omitted: usize,
    },
    /// `None` when the diff no longer holds the file.
    FileHunks {
        call: CallId,
        file: Option<FileDiff>,
    },
    CloseCheck {
        call: CallId,
        check: CloseCheck,
    },
    RemoveCheck {
        call: CallId,
        check: RemoveCheck,
    },
    PlanDraft {
        call: CallId,
        draft: PlanDraft,
    },
    /// A request that has no other answer succeeded.
    Done {
        call: CallId,
    },
    Comments {
        call: CallId,
        comments: Vec<ReviewComment>,
    },
    /// Sent to every client when a comment is added, sent or resolved.
    CommentChanged {
        comment: ReviewComment,
    },
    /// Sent to every client when a comment is deleted.
    CommentDeleted {
        task: TaskId,
        id: CommentId,
    },
    Usage {
        call: CallId,
        usage: Usage,
    },
    /// Sent to every client when the usage of a subscription changed.
    UsageChanged {
        usage: Usage,
    },
    SystemCheck {
        call: CallId,
        check: SystemCheck,
    },
    Stats {
        call: CallId,
        stats: SwarmStats,
    },
    /// Sent to every client when a pull request merged through Swarm.
    StatsChanged {
        stats: SwarmStats,
    },
    Catches {
        call: CallId,
        catches: Vec<Catch>,
    },
    /// The catch after it was recorded: `count` is 1 for a creature caught the first time.
    CatchRecorded {
        call: CallId,
        caught: Catch,
    },
    /// When the creatures of the last 24 hours came, in milliseconds since the Unix epoch,
    /// the first first.
    Visits {
        call: CallId,
        starts: Vec<u64>,
    },
    /// Sent to every client when an agent asked for a large or a small worker tile.
    TileRequest {
        agent: AgentId,
        large: bool,
    },
    /// Sent to every client when something needs the user.
    Notice {
        notice: Notice,
    },
    GithubStatus {
        call: CallId,
        status: GithubStatus,
    },
    Branches {
        call: CallId,
        branches: Vec<String>,
    },
    TaskBranches {
        call: CallId,
        branches: TaskBranchList,
    },
    /// `error` says why the file does not parse; `fields` are the defaults then.
    /// `pre_push_hook` names the tool behind the project's git pre-push hook, if it has one.
    ProjectConfig {
        call: CallId,
        fields: ProjectConfigFields,
        error: Option<String>,
        #[serde(default)]
        pre_push_hook: Option<String>,
    },
    Prompts {
        call: CallId,
        prompts: Vec<PromptInfo>,
    },
    PromptFile {
        call: CallId,
        path: PathBuf,
    },
    PrPanel {
        call: CallId,
        panel: PrPanel,
    },
    /// Sent to every client whenever a check of a run starts or ends.
    ChecksChanged {
        run: ChecksRun,
    },
    /// Sent to every client when the task orchestrator sends a pull request draft.
    PrDraftChanged {
        task: TaskId,
        draft: PrDraft,
    },
    /// Sent to every client when a worker posts a story for the task.
    StoryChanged {
        task: TaskId,
    },
    /// The grill agent wrote the project's plan draft.
    PlanDraftChanged {
        project: ProjectId,
        text: String,
    },
    /// Sent to every client when a close of the task starts a step. The first step is
    /// sent before anything stops, also for a close after a merge.
    CloseProgress {
        task: TaskId,
        step: CloseStep,
    },
    /// Sent to every client when a close of the task stopped. The task stays open.
    CloseFailed {
        task: TaskId,
        reason: CloseFailure,
    },
    PrStatus {
        call: CallId,
        pull_request: PullRequest,
    },
    ReviewMarks {
        call: CallId,
        marks: Vec<ReviewMark>,
    },
    /// `None` when the task has no story.
    TaskStory {
        call: CallId,
        story: Option<StoryView>,
    },
    /// The lines of the file on each side of the diff: line `n` of a [`DiffLine`] on the
    /// old side is `old[n - 1]`. `None` for a side without the file, or a text file
    /// that is binary, over 1 MB, or cannot be read.
    FileTexts {
        call: CallId,
        old: Option<Vec<String>>,
        new: Option<Vec<String>>,
    },
    /// Sent right after the daemon's `Hello`. The client's next frame must be
    /// [`Request::Prove`] with the same `nonce`.
    Challenge {
        nonce: String,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("socket error: {0}")]
    Io(#[from] io::Error),
    #[error("cannot encode or decode a frame: {0}")]
    Codec(#[from] postcard::Error),
    #[error("frame of {0} bytes is over the limit")]
    TooLarge(usize),
}

/// Encodes one length-prefixed frame, ready to write to any number of clients.
pub fn encode<T: Serialize>(message: &T) -> Result<Vec<u8>, FrameError> {
    let mut frame = postcard::to_extend(message, vec![0; 4])?;
    let length = frame.len() - 4;
    let prefix = u32::try_from(length).map_err(|_| FrameError::TooLarge(length))?;

    frame[..4].copy_from_slice(&prefix.to_le_bytes());

    Ok(frame)
}

pub fn write<T: Serialize>(writer: &mut impl Write, message: &T) -> Result<(), FrameError> {
    let frame = encode(message)?;
    writer.write_all(&frame)?;

    Ok(())
}

/// Reads one frame into `buffer` and decodes it. `buffer` is reused between calls.
pub fn read<T: DeserializeOwned>(
    reader: &mut impl Read,
    buffer: &mut Vec<u8>,
) -> Result<T, FrameError> {
    let mut prefix = [0; 4];
    reader.read_exact(&mut prefix)?;

    let length = u32::from_le_bytes(prefix) as usize;
    if length > MAX_FRAME {
        return Err(FrameError::TooLarge(length));
    }

    buffer.resize(length, 0);
    reader.read_exact(buffer)?;

    Ok(postcard::from_bytes(buffer)?)
}

/// Where the daemon keeps its socket, database and log.
#[derive(Debug, Clone)]
pub struct Paths {
    pub data: PathBuf,
    pub socket: PathBuf,
    pub database: PathBuf,
    pub log: PathBuf,
}

impl Paths {
    /// `~/Library/Application Support/Swarm`.
    pub fn new() -> io::Result<Self> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is not set"))?;

        Ok(Self::in_dir(home.join("Library/Application Support/Swarm")))
    }

    /// Everything inside `data`. The socket moves to the user's private temp folder
    /// when `data` makes it too long for macOS.
    pub fn in_dir(data: PathBuf) -> Self {
        let socket = data.join("daemon.sock");
        let socket = if socket.as_os_str().len() < MAX_SOCKET_PATH {
            socket
        } else {
            user_temp_dir().join("swarm").join("daemon.sock")
        };

        Self {
            database: data.join("swarm.db"),
            log: data.join("daemon.log"),
            socket,
            data,
        }
    }
}

/// The per-user temp folder macOS creates with mode 0700, unlike `/tmp`.
fn user_temp_dir() -> PathBuf {
    let mut buffer = vec![0_u8; 1024];

    // SAFETY: the buffer is valid for its full length, which is passed as the size.
    let length = unsafe {
        libc::confstr(
            libc::_CS_DARWIN_USER_TEMP_DIR,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        )
    };

    if length == 0 || length > buffer.len() {
        return std::env::temp_dir();
    }

    buffer.truncate(length - 1);
    PathBuf::from(std::ffi::OsString::from_vec(buffer))
}

/// Refuses a folder that another user owns or others can open, so nobody else can
/// plant a socket there. Both the daemon and the client check the socket's folder.
pub fn check_private_dir(path: &Path) -> io::Result<()> {
    let metadata = std::fs::metadata(path)?;

    // SAFETY: getuid has no preconditions and cannot fail.
    let user = unsafe { libc::getuid() };

    if metadata.uid() != user || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} must be owned by you with mode 0700", path.display()),
        ));
    }

    Ok(())
}

const MAX_SLUG_CHARS: usize = 50;

/// Lowercase letters and digits, with runs of anything else turned into one `-`, cut at
/// 50 characters. `None` when the name has no letters or digits.
#[must_use]
pub fn task_slug(name: &str) -> Option<String> {
    let mut slug = String::new();
    let mut pending_dash = false;

    for character in name.chars().flat_map(char::to_lowercase) {
        if character.is_ascii_lowercase() || character.is_ascii_digit() {
            if pending_dash && !slug.is_empty() {
                slug.push('-');
            }
            pending_dash = false;
            slug.push(character);
        } else {
            pending_dash = true;
        }
    }

    slug.truncate(MAX_SLUG_CHARS);
    let slug = slug.trim_end_matches('-').to_owned();

    (!slug.is_empty()).then_some(slug)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_becomes_a_slug() {
        assert_eq!(
            task_slug("Fix the Login  bug!").as_deref(),
            Some("fix-the-login-bug")
        );
    }

    #[test]
    fn edge_characters_are_trimmed() {
        assert_eq!(
            task_slug("--Hello, World--").as_deref(),
            Some("hello-world")
        );
    }

    #[test]
    fn a_slug_is_cut_at_fifty_characters() {
        let name = "a".repeat(80);

        assert_eq!(task_slug(&name).map(|slug| slug.len()), Some(50));
    }

    #[test]
    fn a_cut_slug_does_not_end_in_a_dash() {
        let name = format!("{} b", "a".repeat(49));

        assert_eq!(task_slug(&name).as_deref(), Some("a".repeat(49).as_str()));
    }

    #[test]
    fn a_name_without_letters_has_no_slug() {
        assert_eq!(task_slug("!!! ???"), None);
    }

    #[test]
    fn a_frame_round_trips() {
        let message = Request::Attach {
            id: TerminalId(7),
            history: 1_000,
        };

        let frame = encode(&message).unwrap();
        let back: Request = read(&mut frame.as_slice(), &mut Vec::new()).unwrap();

        assert_eq!(back, message);
    }

    #[test]
    fn a_huge_length_prefix_is_refused() {
        let frame = u32::MAX.to_le_bytes();

        let result: Result<Request, _> = read(&mut frame.as_slice(), &mut Vec::new());

        assert!(matches!(result, Err(FrameError::TooLarge(_))));
    }

    fn step_comment(code: Vec<story::CodeRef>) -> ReviewComment {
        ReviewComment {
            id: CommentId(1),
            task: TaskId(2),
            parent: None,
            source: ReviewSource::Merged,
            anchor: CommentAnchor::Step(StepAnchor {
                step: Some("s1".to_owned()),
                title: "Step".to_owned(),
                code,
                finding: None,
            }),
            body: "text".to_owned(),
            state: CommentState::Pending,
            to: None,
            outdated: false,
            created_at: 3,
            sent_at: None,
            delivered_at: None,
        }
    }

    #[test]
    fn a_step_comment_with_a_whole_file_ref_round_trips() {
        let comment = step_comment(vec![
            story::CodeRef {
                path: "a.rs".to_owned(),
                lines: None,
            },
            story::CodeRef {
                path: "b.rs".to_owned(),
                lines: Some([3, 9]),
            },
        ]);

        let bytes = postcard::to_stdvec(&comment).unwrap();
        let back: ReviewComment = postcard::from_bytes(&bytes).unwrap();

        assert_eq!(back, comment);
    }

    #[test]
    fn a_story_view_with_findings_round_trips() {
        let view = StoryView {
            task: TaskId(2),
            commit: "abc".to_owned(),
            head: "def".to_owned(),
            fingerprint: 7,
            json: "{}".to_owned(),
            posted_at: 5,
            steps: Vec::new(),
            not_in_story: vec![NotInStory {
                path: "c.rs".to_owned(),
                lines: vec![(1, 2)],
            }],
            findings: vec![FindingCode {
                id: "f1".to_owned(),
                code: vec![
                    story::CodeRef {
                        path: "a.rs".to_owned(),
                        lines: None,
                    },
                    story::CodeRef {
                        path: "b.rs".to_owned(),
                        lines: Some([1, 4]),
                    },
                ],
            }],
            marks: Vec::new(),
            dismissed: vec!["f2".to_owned()],
        };

        let bytes = postcard::to_stdvec(&view).unwrap();
        let back: StoryView = postcard::from_bytes(&bytes).unwrap();

        assert_eq!(back, view);
    }

    #[test]
    fn a_code_ref_without_lines_still_parses_from_json() {
        let parsed: story::CodeRef = serde_json::from_str(r#"{"path":"a.rs"}"#).unwrap();

        assert_eq!(parsed.lines, None);
    }

    fn agent(lifecycle: AgentLifecycle, status: AgentStatus) -> AgentInfo {
        AgentInfo {
            id: AgentId(1),
            project: ProjectId(1),
            task: Some(TaskId(1)),
            role: AgentRole::Worker,
            kind: AgentKind::ClaudeCode,
            model: String::new(),
            name: "worker".to_owned(),
            worktree: PathBuf::new(),
            branch: String::new(),
            terminal: None,
            status,
            message: None,
            lifecycle,
            revision: 0,
            created_at: 0,
            started_at: None,
            ended_at: None,
            story_writer: false,
        }
    }

    #[test]
    fn an_agent_that_starts_or_works_is_busy() {
        assert!(agent(AgentLifecycle::Starting, AgentStatus::Idle).is_busy());
        assert!(agent(AgentLifecycle::Running, AgentStatus::Working).is_busy());
        assert!(agent(AgentLifecycle::Running, AgentStatus::Unknown).is_busy());
    }

    #[test]
    fn an_agent_that_rests_or_ended_is_not_busy() {
        assert!(!agent(AgentLifecycle::Running, AgentStatus::Done).is_busy());
        assert!(!agent(AgentLifecycle::Stopped, AgentStatus::Working).is_busy());
        assert!(!agent(AgentLifecycle::Resumable, AgentStatus::Working).is_busy());
    }
}
