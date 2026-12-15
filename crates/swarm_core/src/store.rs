//! The daemon's SQLite database (ADR 0005). Only the daemon opens it.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension as _, params};
use serde::Serialize;
use serde::de::DeserializeOwned;
use swarm_protocol::agent::InboxMessage;
use swarm_protocol::{
    AgentId, AgentInfo, AgentKind, AgentLifecycle, AgentRole, AgentStatus, BranchSource, Catch,
    CommentAnchor, CommentId, CommentState, CreateTerminal, DiffSide, LineAnchor, MessageId,
    MessageInfo, MessageKind, NewComment, PrLink, ProjectId, ReviewComment, ReviewMark, StoryMark,
    TaskId, TaskInfo, TerminalId, TerminalKind,
};
use swarm_term::ExitStatus;

use crate::Error;

/// How long a locked database makes a statement wait.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// One entry per schema version; `PRAGMA user_version` counts how many ran. Never edit
/// an entry that shipped: add a new one.
const MIGRATIONS: &[&str] = &[
    "CREATE TABLE terminals (
        id INTEGER PRIMARY KEY,
        kind TEXT NOT NULL,
        task TEXT,
        command TEXT NOT NULL,
        cwd TEXT,
        pid INTEGER,
        started_us INTEGER,
        status TEXT NOT NULL,
        exit TEXT,
        created_at INTEGER NOT NULL
    )",
    "CREATE TABLE projects (
        id INTEGER PRIMARY KEY,
        path TEXT NOT NULL UNIQUE,
        name TEXT NOT NULL,
        added_at INTEGER NOT NULL
    );
    CREATE TABLE tasks (
        id INTEGER PRIMARY KEY,
        project INTEGER NOT NULL REFERENCES projects(id),
        name TEXT NOT NULL,
        branch TEXT NOT NULL,
        base TEXT NOT NULL,
        worktree TEXT NOT NULL,
        ports TEXT NOT NULL,
        setup_terminal INTEGER,
        created_at INTEGER NOT NULL
    )",
    "ALTER TABLE tasks ADD COLUMN setup_exit TEXT",
    "CREATE TABLE agents (
        id INTEGER PRIMARY KEY,
        task INTEGER NOT NULL REFERENCES tasks(id),
        role TEXT NOT NULL,
        kind TEXT NOT NULL,
        model TEXT NOT NULL,
        session_id TEXT,
        terminal INTEGER,
        status TEXT NOT NULL,
        message TEXT,
        lifecycle TEXT NOT NULL,
        revision INTEGER NOT NULL DEFAULT 0,
        session_confirmed INTEGER NOT NULL DEFAULT 0,
        created_at INTEGER NOT NULL
    )",
    "ALTER TABLE tasks ADD COLUMN briefed INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE tasks ADD COLUMN created_by INTEGER",
    // SQLite cannot make a column nullable in place, so the table is rebuilt.
    "CREATE TABLE agents_rebuilt (
        id INTEGER PRIMARY KEY,
        project INTEGER NOT NULL REFERENCES projects(id),
        task INTEGER REFERENCES tasks(id),
        role TEXT NOT NULL,
        kind TEXT NOT NULL,
        model TEXT NOT NULL,
        session_id TEXT,
        terminal INTEGER,
        status TEXT NOT NULL,
        message TEXT,
        lifecycle TEXT NOT NULL,
        revision INTEGER NOT NULL DEFAULT 0,
        session_confirmed INTEGER NOT NULL DEFAULT 0,
        created_at INTEGER NOT NULL,
        name TEXT NOT NULL,
        worktree TEXT NOT NULL,
        branch TEXT NOT NULL,
        ports TEXT NOT NULL DEFAULT ''
    );
    INSERT INTO agents_rebuilt
        (id, project, task, role, kind, model, session_id, terminal, status, message,
         lifecycle, revision, session_confirmed, created_at, name, worktree, branch)
    SELECT agents.id, tasks.project, agents.task, agents.role, agents.kind, agents.model,
        agents.session_id, agents.terminal, agents.status, agents.message, agents.lifecycle,
        agents.revision, agents.session_confirmed, agents.created_at, 'orchestrator',
        tasks.worktree, tasks.branch
    FROM agents JOIN tasks ON tasks.id = agents.task;
    DROP TABLE agents;
    ALTER TABLE agents_rebuilt RENAME TO agents",
    "CREATE TABLE messages (
        id INTEGER PRIMARY KEY,
        project INTEGER NOT NULL REFERENCES projects(id),
        task INTEGER REFERENCES tasks(id),
        from_agent INTEGER,
        to_agent INTEGER NOT NULL,
        kind TEXT NOT NULL,
        text TEXT NOT NULL,
        sent_at INTEGER NOT NULL,
        delivered_at INTEGER
    );
    CREATE INDEX messages_unread ON messages (to_agent) WHERE delivered_at IS NULL",
    "ALTER TABLE terminals ADD COLUMN owner INTEGER;
    ALTER TABLE terminals ADD COLUMN name TEXT;
    ALTER TABLE terminals ADD COLUMN fixed_cols INTEGER;
    ALTER TABLE terminals ADD COLUMN fixed_rows INTEGER",
    "ALTER TABLE agents ADD COLUMN ended_at INTEGER;
    ALTER TABLE agents ADD COLUMN base_commit TEXT;
    UPDATE agents SET created_at = created_at * 1000",
    "ALTER TABLE agents ADD COLUMN started_at INTEGER",
    "ALTER TABLE tasks ADD COLUMN approved INTEGER;
    ALTER TABLE tasks ADD COLUMN closed_at INTEGER",
    "ALTER TABLE tasks ADD COLUMN closing_at INTEGER",
    "CREATE TABLE comments (
        id INTEGER PRIMARY KEY,
        task INTEGER NOT NULL REFERENCES tasks(id),
        parent INTEGER REFERENCES comments(id),
        source TEXT NOT NULL,
        worktree BLOB NOT NULL,
        path BLOB NOT NULL,
        side TEXT NOT NULL,
        line INTEGER NOT NULL,
        anchor_text TEXT NOT NULL,
        before_text TEXT,
        after_text TEXT,
        body TEXT NOT NULL,
        state TEXT NOT NULL,
        to_agent INTEGER,
        outdated INTEGER NOT NULL DEFAULT 0,
        created_at INTEGER NOT NULL,
        sent_at INTEGER
    );
    CREATE INDEX comments_task ON comments (task)",
    "ALTER TABLE tasks ADD COLUMN pr_number INTEGER;
    ALTER TABLE tasks ADD COLUMN pr_url TEXT;
    ALTER TABLE tasks ADD COLUMN close_after_merge INTEGER NOT NULL DEFAULT 0",
    "ALTER TABLE tasks ADD COLUMN pr_head TEXT;
    ALTER TABLE tasks ADD COLUMN pr_base TEXT",
    // Known limit: the old `post` wrote all messages of a batch first, so a batch split
    // over 64 KiB links every comment to its last message.
    "ALTER TABLE comments ADD COLUMN message INTEGER;
    UPDATE comments SET message = (
        SELECT messages.id FROM messages
        WHERE messages.task = comments.task AND messages.kind = '\"Comment\"'
            AND messages.sent_at <= comments.sent_at
        ORDER BY messages.sent_at DESC, messages.id DESC LIMIT 1
    ) WHERE sent_at IS NOT NULL",
    // One row per task: a merge that is reported twice must not count twice.
    "CREATE TABLE merges (
        id INTEGER PRIMARY KEY,
        task INTEGER NOT NULL UNIQUE,
        merged_at INTEGER NOT NULL
    )",
    // The pull request the user asked Swarm to merge. A queued merge lands later; only a
    // pull request with this mark counts as merged through Swarm.
    "ALTER TABLE tasks ADD COLUMN merge_requested_pr INTEGER",
    // Without AUTOINCREMENT SQLite gives a new row the id of a deleted top row, and a
    // client that cached the old row would show its data on the new one. The tables are
    // rebuilt together: each new table points at the new parents, so no foreign key breaks
    // while the old tables go. They go children first, and the names change at the end.
    "CREATE TABLE projects_rebuilt (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        path TEXT NOT NULL UNIQUE,
        name TEXT NOT NULL,
        added_at INTEGER NOT NULL
    );
    CREATE TABLE tasks_rebuilt (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        project INTEGER NOT NULL REFERENCES projects_rebuilt(id),
        name TEXT NOT NULL,
        branch TEXT NOT NULL,
        base TEXT NOT NULL,
        worktree TEXT NOT NULL,
        ports TEXT NOT NULL,
        setup_terminal INTEGER,
        created_at INTEGER NOT NULL,
        setup_exit TEXT,
        briefed INTEGER NOT NULL DEFAULT 0,
        created_by INTEGER,
        approved INTEGER,
        closed_at INTEGER,
        closing_at INTEGER,
        pr_number INTEGER,
        pr_url TEXT,
        close_after_merge INTEGER NOT NULL DEFAULT 0,
        pr_head TEXT,
        pr_base TEXT,
        merge_requested_pr INTEGER
    );
    CREATE TABLE agents_rebuilt (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        project INTEGER NOT NULL REFERENCES projects_rebuilt(id),
        task INTEGER REFERENCES tasks_rebuilt(id),
        role TEXT NOT NULL,
        kind TEXT NOT NULL,
        model TEXT NOT NULL,
        session_id TEXT,
        terminal INTEGER,
        status TEXT NOT NULL,
        message TEXT,
        lifecycle TEXT NOT NULL,
        revision INTEGER NOT NULL DEFAULT 0,
        session_confirmed INTEGER NOT NULL DEFAULT 0,
        created_at INTEGER NOT NULL,
        name TEXT NOT NULL,
        worktree TEXT NOT NULL,
        branch TEXT NOT NULL,
        ports TEXT NOT NULL DEFAULT '',
        ended_at INTEGER,
        base_commit TEXT,
        started_at INTEGER
    );
    CREATE TABLE messages_rebuilt (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        project INTEGER NOT NULL REFERENCES projects_rebuilt(id),
        task INTEGER REFERENCES tasks_rebuilt(id),
        from_agent INTEGER,
        to_agent INTEGER NOT NULL,
        kind TEXT NOT NULL,
        text TEXT NOT NULL,
        sent_at INTEGER NOT NULL,
        delivered_at INTEGER
    );
    CREATE TABLE comments_rebuilt (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        task INTEGER NOT NULL REFERENCES tasks_rebuilt(id),
        parent INTEGER REFERENCES comments_rebuilt(id),
        source TEXT NOT NULL,
        worktree BLOB NOT NULL,
        path BLOB NOT NULL,
        side TEXT NOT NULL,
        line INTEGER NOT NULL,
        anchor_text TEXT NOT NULL,
        before_text TEXT,
        after_text TEXT,
        body TEXT NOT NULL,
        state TEXT NOT NULL,
        to_agent INTEGER,
        outdated INTEGER NOT NULL DEFAULT 0,
        created_at INTEGER NOT NULL,
        sent_at INTEGER,
        message INTEGER
    );
    INSERT INTO projects_rebuilt (id, path, name, added_at)
        SELECT id, path, name, added_at FROM projects;
    INSERT INTO tasks_rebuilt
        (id, project, name, branch, base, worktree, ports, setup_terminal, created_at,
         setup_exit, briefed, created_by, approved, closed_at, closing_at, pr_number, pr_url,
         close_after_merge, pr_head, pr_base, merge_requested_pr)
        SELECT id, project, name, branch, base, worktree, ports, setup_terminal, created_at,
            setup_exit, briefed, created_by, approved, closed_at, closing_at, pr_number, pr_url,
            close_after_merge, pr_head, pr_base, merge_requested_pr
        FROM tasks;
    INSERT INTO agents_rebuilt
        (id, project, task, role, kind, model, session_id, terminal, status, message,
         lifecycle, revision, session_confirmed, created_at, name, worktree, branch, ports,
         ended_at, base_commit, started_at)
        SELECT id, project, task, role, kind, model, session_id, terminal, status, message,
            lifecycle, revision, session_confirmed, created_at, name, worktree, branch, ports,
            ended_at, base_commit, started_at
        FROM agents;
    INSERT INTO messages_rebuilt
        (id, project, task, from_agent, to_agent, kind, text, sent_at, delivered_at)
        SELECT id, project, task, from_agent, to_agent, kind, text, sent_at, delivered_at
        FROM messages;
    INSERT INTO comments_rebuilt
        (id, task, parent, source, worktree, path, side, line, anchor_text, before_text,
         after_text, body, state, to_agent, outdated, created_at, sent_at, message)
        SELECT id, task, parent, source, worktree, path, side, line, anchor_text, before_text,
            after_text, body, state, to_agent, outdated, created_at, sent_at, message
        FROM comments;
    DROP TABLE comments;
    DROP TABLE messages;
    DROP TABLE agents;
    DROP TABLE tasks;
    DROP TABLE projects;
    ALTER TABLE projects_rebuilt RENAME TO projects;
    ALTER TABLE tasks_rebuilt RENAME TO tasks;
    ALTER TABLE agents_rebuilt RENAME TO agents;
    ALTER TABLE messages_rebuilt RENAME TO messages;
    ALTER TABLE comments_rebuilt RENAME TO comments;
    CREATE INDEX messages_unread ON messages (to_agent) WHERE delivered_at IS NULL;
    CREATE INDEX comments_task ON comments (task)",
    // The plan the user has written for the Start orchestrator but not sent yet.
    "ALTER TABLE projects ADD COLUMN plan_draft TEXT;",
    // The Merged diff changed after the approval, and the files the user viewed or folded
    // in Review, each with the digest the file had then.
    "ALTER TABLE tasks ADD COLUMN approval_stale INTEGER NOT NULL DEFAULT 0;
    CREATE TABLE review_marks (
        task INTEGER NOT NULL REFERENCES tasks(id),
        worktree BLOB NOT NULL,
        path BLOB NOT NULL,
        viewed INTEGER,
        folded INTEGER,
        PRIMARY KEY (task, worktree, path)
    )",
    // The Field guide: one row for each creature the user caught.
    "CREATE TABLE catches (
        creature TEXT PRIMARY KEY,
        first_caught_at INTEGER NOT NULL,
        count INTEGER NOT NULL
    )",
    // When each creature of the Field guide came, so the daily cap holds across restarts.
    "CREATE TABLE creature_visits (
        started_at INTEGER PRIMARY KEY
    )",
    // A stop's SIGHUP made Claude Code exit with 129, which showed as an error.
    "UPDATE agents SET status = '\"Unknown\"', message = NULL
     WHERE status = '\"Error\"' AND message = 'Exited with code 129'
       AND lifecycle IN ('\"Resumable\"', '\"Stopped\"')",
    // How a task's branch was made decides whether a rename renames it.
    "ALTER TABLE tasks ADD COLUMN branch_source TEXT NOT NULL DEFAULT 'derived'",
    // The review story of a task, checked at one commit against the Merged diff.
    "CREATE TABLE stories (
        task INTEGER PRIMARY KEY REFERENCES tasks(id),
        commit_sha TEXT NOT NULL,
        fingerprint INTEGER NOT NULL,
        json TEXT NOT NULL,
        agent INTEGER,
        posted_at INTEGER NOT NULL
    )",
    "ALTER TABLE agents ADD COLUMN story_writer INTEGER NOT NULL DEFAULT 0",
    // The steps of a review story the user marked reviewed, with the digest of their code.
    "CREATE TABLE story_marks (
        task INTEGER NOT NULL REFERENCES tasks(id),
        step TEXT NOT NULL,
        digest INTEGER NOT NULL,
        PRIMARY KEY (task, step)
    )",
    // The step or story a comment is about, as JSON; NULL for a line comment.
    "ALTER TABLE comments ADD COLUMN step_anchor TEXT",
    // The findings of a review story the user marked as not an issue.
    "CREATE TABLE story_dismissals (
        task INTEGER NOT NULL REFERENCES tasks(id),
        finding TEXT NOT NULL,
        PRIMARY KEY (task, finding)
    )",
];

/// The hundredth merge is the one that makes the queen bee.
const QUEEN_MERGES: u64 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Starting,
    Running,
    Exited,
    /// Stopped by recovery after a daemon crash.
    Stopped,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Exited => "exited",
            Self::Stopped => "stopped",
        }
    }
}

/// A terminal that an earlier daemon left unfinished.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leftover {
    pub id: TerminalId,
    pub command: String,
    pub pid: Option<i32>,
    /// Process start time in microseconds since the epoch; guards against PID reuse.
    pub started_us: Option<u64>,
}

/// What an agent gave a process terminal it started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessMeta {
    pub owner: AgentId,
    pub name: Option<String>,
}

/// A project row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredProject {
    pub id: ProjectId,
    pub path: PathBuf,
    pub name: String,
}

/// A task to record.
#[derive(Debug, Clone, Copy)]
pub struct NewTask<'a> {
    pub project: ProjectId,
    pub name: &'a str,
    pub branch: &'a str,
    pub base: &'a str,
    /// The branch the pull request merges into.
    pub pr_base: &'a str,
    pub worktree: &'a Path,
    pub ports: &'a [u16],
    pub branch_source: BranchSource,
}

/// An agent to record. It starts `Unknown` and `Starting`.
#[derive(Debug, Clone, Copy)]
pub struct NewAgent<'a> {
    pub project: ProjectId,
    /// `None` for a Start orchestrator.
    pub task: Option<TaskId>,
    pub role: AgentRole,
    pub kind: AgentKind,
    pub model: &'a str,
    pub session_id: Option<&'a str>,
    pub name: &'a str,
    pub worktree: &'a Path,
    pub branch: &'a str,
    /// The ports a worker reserved; empty for the others.
    pub ports: &'a [u16],
    /// A worker that writes the review story of its task.
    pub story_writer: bool,
}

/// The most bytes of text one message, brief or report may hold.
pub const MAX_MESSAGE_BYTES: usize = 64 << 10;

/// A message to record.
#[derive(Debug, Clone, Copy)]
pub struct NewMessage<'a> {
    pub project: ProjectId,
    pub task: Option<TaskId>,
    /// `None` when Swarm sends it.
    pub from: Option<AgentId>,
    pub to: AgentId,
    pub kind: MessageKind,
    pub text: &'a str,
    /// The recipient got it another way, for example as its first message.
    pub delivered: bool,
}

/// Messages that just counted as delivered, with the time they did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivery {
    pub ids: Vec<MessageId>,
    /// Milliseconds since the Unix epoch.
    pub delivered_at: u64,
}

/// An agent row with the session that [`AgentInfo`] does not carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredAgent {
    pub info: AgentInfo,
    pub session_id: Option<String>,
    /// The agent itself reported the session, so a real conversation exists.
    pub session_confirmed: bool,
    /// A worker that writes the review story of its task.
    pub story_writer: bool,
}

/// A review story to keep.
#[derive(Debug, Clone, Copy)]
pub struct NewStory<'a> {
    pub task: TaskId,
    pub commit: &'a str,
    /// The fingerprint of the Merged diff at `commit`.
    pub fingerprint: u64,
    pub json: &'a str,
    pub agent: AgentId,
}

/// The review story of a task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredStory {
    pub task: TaskId,
    pub commit: String,
    pub fingerprint: u64,
    pub json: String,
    pub agent: Option<AgentId>,
    /// Milliseconds since the Unix epoch.
    pub posted_at: u64,
}

pub struct Store {
    connection: Connection,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self, Error> {
        let connection = Connection::open(path)?;
        connection.busy_timeout(BUSY_TIMEOUT)?;
        connection
            .pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get::<_, String>(0))?;

        Self::migrated(connection)
    }

    pub fn open_in_memory() -> Result<Self, Error> {
        Self::migrated(Connection::open_in_memory()?)
    }

    fn migrated(mut connection: Connection) -> Result<Self, Error> {
        let version: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
        let applied = usize::try_from(version)
            .map_err(|_| Error::Invalid(format!("the database version {version} is negative")))?;

        for (index, migration) in MIGRATIONS.iter().enumerate().skip(applied) {
            let transaction = connection.transaction()?;
            transaction.execute_batch(migration)?;
            let version = i64::try_from(index + 1)
                .map_err(|_| Error::Invalid("too many migrations".to_owned()))?;
            transaction.pragma_update(None, "user_version", version)?;
            transaction.commit()?;
        }

        Ok(Self { connection })
    }

    /// Runs `work` as one transaction: a failure undoes everything it wrote.
    pub fn atomically<T>(&self, work: impl FnOnce(&Self) -> Result<T, Error>) -> Result<T, Error> {
        let transaction = self.connection.unchecked_transaction()?;
        let value = work(self)?;
        transaction.commit()?;

        Ok(value)
    }

    /// Written before the process starts (ADR 0005). The row id is the terminal id,
    /// so ids never repeat across restarts.
    pub fn insert_starting(&self, request: &CreateTerminal) -> Result<TerminalId, Error> {
        let command = serde_json::to_string(&request.command)?;
        let cwd = request
            .cwd
            .as_ref()
            .map(|cwd| cwd.to_string_lossy().into_owned());

        self.connection.execute(
            "INSERT INTO terminals (kind, task, command, cwd, status, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                kind_name(request.kind),
                request.task,
                command,
                cwd,
                Status::Starting.as_str(),
                now_seconds()
            ],
        )?;

        Ok(TerminalId(from_row(self.connection.last_insert_rowid())?))
    }

    /// Records who started a process terminal and what they called it.
    pub fn set_process(&self, id: TerminalId, meta: &ProcessMeta) -> Result<(), Error> {
        self.connection.execute(
            "UPDATE terminals SET owner = ?1, name = ?2 WHERE id = ?3",
            params![to_row(meta.owner.0)?, meta.name, to_row(id.0)?],
        )?;

        Ok(())
    }

    /// `None` for a terminal no agent started.
    pub fn process(&self, id: TerminalId) -> Result<Option<ProcessMeta>, Error> {
        let row = self
            .connection
            .query_row(
                "SELECT owner, name FROM terminals WHERE id = ?1",
                params![to_row(id.0)?],
                |row| {
                    Ok((
                        row.get::<_, Option<i64>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                    ))
                },
            )
            .optional()?;

        Ok(match row {
            Some((Some(owner), name)) => Some(ProcessMeta {
                owner: AgentId(owner.unsigned_abs()),
                name,
            }),
            _ => None,
        })
    }

    pub fn mark_running(
        &self,
        id: TerminalId,
        pid: Option<u32>,
        started_us: Option<u64>,
    ) -> Result<(), Error> {
        let started_us = started_us.map(to_row).transpose()?;

        self.connection.execute(
            "UPDATE terminals SET status = ?1, pid = ?2, started_us = ?3 WHERE id = ?4",
            params![Status::Running.as_str(), pid, started_us, to_row(id.0)?],
        )?;

        Ok(())
    }

    pub fn mark_exited(&self, id: TerminalId, exit: Option<&ExitStatus>) -> Result<(), Error> {
        let exit = exit.map(serde_json::to_string).transpose()?;

        self.connection.execute(
            "UPDATE terminals SET status = ?1, exit = ?2 WHERE id = ?3",
            params![Status::Exited.as_str(), exit, to_row(id.0)?],
        )?;

        Ok(())
    }

    pub fn mark_stopped(&self, id: TerminalId) -> Result<(), Error> {
        self.connection.execute(
            "UPDATE terminals SET status = ?1 WHERE id = ?2",
            params![Status::Stopped.as_str(), to_row(id.0)?],
        )?;

        Ok(())
    }

    pub fn status(&self, id: TerminalId) -> Result<Status, Error> {
        let status: String = self.connection.query_row(
            "SELECT status FROM terminals WHERE id = ?1",
            params![to_row(id.0)?],
            |row| row.get(0),
        )?;

        [
            Status::Starting,
            Status::Running,
            Status::Exited,
            Status::Stopped,
        ]
        .into_iter()
        .find(|candidate| candidate.as_str() == status)
        .ok_or_else(|| Error::Invalid(format!("unknown status {status:?}")))
    }

    /// Rows that no daemon finished. Call it once at startup, before this run creates
    /// any row, so the result holds only leftovers.
    pub fn leftovers(&self) -> Result<Vec<Leftover>, Error> {
        let mut statement = self.connection.prepare(
            "SELECT id, command, pid, started_us FROM terminals
             WHERE status IN (?1, ?2) ORDER BY id",
        )?;

        let rows = statement.query_map(
            params![Status::Starting.as_str(), Status::Running.as_str()],
            |row| {
                let id: i64 = row.get(0)?;
                let command: String = row.get(1)?;
                let pid: Option<i64> = row.get(2)?;
                let started_us: Option<i64> = row.get(3)?;

                Ok(Leftover {
                    id: TerminalId(id.unsigned_abs()),
                    command: command_label(&command),
                    pid: pid.and_then(|pid| i32::try_from(pid).ok()),
                    started_us: started_us.and_then(|started| u64::try_from(started).ok()),
                })
            },
        )?;

        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Adds the project, or returns the existing one with the same path.
    pub fn add_project(&self, path: &Path, name: &str) -> Result<StoredProject, Error> {
        let path_text = path.to_string_lossy();

        self.connection.execute(
            "INSERT OR IGNORE INTO projects (path, name, added_at) VALUES (?1, ?2, ?3)",
            params![path_text, name, now_seconds()],
        )?;

        self.connection
            .query_row(
                "SELECT id, path, name FROM projects WHERE path = ?1",
                params![path_text],
                project_from_row,
            )
            .map_err(Error::from)
    }

    pub fn project(&self, id: ProjectId) -> Result<Option<StoredProject>, Error> {
        Ok(self
            .connection
            .query_row(
                "SELECT id, path, name FROM projects WHERE id = ?1",
                params![to_row(id.0)?],
                project_from_row,
            )
            .optional()?)
    }

    pub fn list_projects(&self) -> Result<Vec<StoredProject>, Error> {
        let mut statement = self
            .connection
            .prepare("SELECT id, path, name FROM projects ORDER BY id")?;
        let rows = statement.query_map([], project_from_row)?;

        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The plan the user wrote for the project and did not send yet.
    pub fn plan_draft(&self, id: ProjectId) -> Result<Option<String>, Error> {
        self.connection
            .query_row(
                "SELECT plan_draft FROM projects WHERE id = ?1",
                params![to_row(id.0)?],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(Error::UnknownProject(id.0))
    }

    /// Stores the project's plan draft; `None` clears it.
    pub fn set_plan_draft(&self, id: ProjectId, text: Option<&str>) -> Result<(), Error> {
        let changed = self.connection.execute(
            "UPDATE projects SET plan_draft = ?1 WHERE id = ?2",
            params![text, to_row(id.0)?],
        )?;

        if changed == 0 {
            return Err(Error::UnknownProject(id.0));
        }

        Ok(())
    }

    /// Fails when the project is unknown or still has open tasks. The message names them.
    pub fn check_removable(&self, id: ProjectId) -> Result<(), Error> {
        if self.project(id)?.is_none() {
            return Err(Error::UnknownProject(id.0));
        }

        let open = self.list_tasks(id)?;
        if open.is_empty() {
            return Ok(());
        }

        let names: Vec<&str> = open.iter().map(|task| task.name.as_str()).collect();
        let noun = if names.len() == 1 { "task" } else { "tasks" };

        Err(Error::Invalid(format!(
            "close its {} {noun} first: {}",
            names.len(),
            names.join(", ")
        )))
    }

    /// Deletes the project and everything recorded for it, in one transaction. The
    /// closed tasks go with their agents, messages and comments. Refuses like
    /// [`Self::check_removable`], checked inside the transaction.
    pub fn remove_project(&self, id: ProjectId) -> Result<(), Error> {
        self.atomically(|store| {
            store.check_removable(id)?;

            let project = to_row(id.0)?;
            let of_project = "SELECT id FROM tasks WHERE project = ?1";

            store.connection.execute(
                &format!("DELETE FROM comments WHERE task IN ({of_project})"),
                params![project],
            )?;
            store.connection.execute(
                &format!("DELETE FROM review_marks WHERE task IN ({of_project})"),
                params![project],
            )?;
            store.connection.execute(
                &format!("DELETE FROM stories WHERE task IN ({of_project})"),
                params![project],
            )?;
            store.connection.execute(
                &format!("DELETE FROM story_marks WHERE task IN ({of_project})"),
                params![project],
            )?;
            store.connection.execute(
                &format!("DELETE FROM story_dismissals WHERE task IN ({of_project})"),
                params![project],
            )?;
            // Merges stay: the count outlives the project, and no later task gets an id
            // of a deleted one.
            store
                .connection
                .execute("DELETE FROM messages WHERE project = ?1", params![project])?;
            store
                .connection
                .execute("DELETE FROM agents WHERE project = ?1", params![project])?;
            store
                .connection
                .execute("DELETE FROM tasks WHERE project = ?1", params![project])?;
            store
                .connection
                .execute("DELETE FROM projects WHERE id = ?1", params![project])?;

            Ok(())
        })
    }

    pub fn add_task(&self, task: &NewTask<'_>) -> Result<TaskInfo, Error> {
        self.add_task_by(task, None)
    }

    /// Records a task made by `created_by`, the Start orchestrator that asked for it.
    pub fn add_task_by(
        &self,
        task: &NewTask<'_>,
        created_by: Option<AgentId>,
    ) -> Result<TaskInfo, Error> {
        let ports = join_ports(task.ports);
        let creator = created_by.map(|agent| to_row(agent.0)).transpose()?;

        self.connection.execute(
            "INSERT INTO tasks (project, name, branch, base, worktree, ports, created_at,
                 created_by, pr_base, branch_source)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                to_row(task.project.0)?,
                task.name,
                task.branch,
                task.base,
                task.worktree.to_string_lossy(),
                ports,
                now_seconds(),
                creator,
                task.pr_base,
                branch_source_name(task.branch_source)
            ],
        )?;

        Ok(TaskInfo {
            id: TaskId(from_row(self.connection.last_insert_rowid())?),
            project: task.project,
            name: task.name.to_owned(),
            branch: task.branch.to_owned(),
            base: task.base.to_owned(),
            worktree: task.worktree.to_owned(),
            ports: task.ports.to_vec(),
            setup_terminal: None,
            setup_exit: None,
            agents: Vec::new(),
            created_by,
            briefed: false,
            approved: None,
            approval_stale: false,
            closed: false,
            pr_base: task.pr_base.to_owned(),
            pull_request: None,
            close_after_merge: false,
            branch_source: task.branch_source,
        })
    }

    /// The open tasks of the project; closed ones are never listed.
    pub fn list_tasks(&self, project: ProjectId) -> Result<Vec<TaskInfo>, Error> {
        let mut statement = self.connection.prepare(&format!(
            "{TASK_COLUMNS} WHERE project = ?1 AND closed_at IS NULL ORDER BY id"
        ))?;
        let rows = statement.query_map(params![to_row(project.0)?], task_from_row)?;

        let mut tasks: Vec<TaskInfo> = rows.collect::<rusqlite::Result<_>>()?;
        for task in &mut tasks {
            task.agents = self.list_agents(task.id)?;
        }

        Ok(tasks)
    }

    /// An open task. A closed task looks like one that never existed.
    pub fn task(&self, id: TaskId) -> Result<Option<TaskInfo>, Error> {
        Ok(self.task_including_closed(id)?.filter(|task| !task.closed))
    }

    pub fn task_including_closed(&self, id: TaskId) -> Result<Option<TaskInfo>, Error> {
        let task = self
            .connection
            .query_row(
                &format!("{TASK_COLUMNS} WHERE id = ?1"),
                params![to_row(id.0)?],
                task_from_row,
            )
            .optional()?;

        task.map(|mut task| {
            task.agents = self.list_agents(task.id)?;

            Ok(task)
        })
        .transpose()
    }

    /// Gives the task a new name and branch. The agents that work on the old branch follow.
    pub fn rename_task(&mut self, id: TaskId, name: &str, branch: &str) -> Result<(), Error> {
        let transaction = self.connection.transaction()?;
        let task = to_row(id.0)?;

        transaction.execute(
            "UPDATE agents SET branch = ?1
             WHERE task = ?2 AND branch = (SELECT branch FROM tasks WHERE id = ?2)",
            params![branch, task],
        )?;
        transaction.execute(
            "UPDATE tasks SET name = ?1, branch = ?2 WHERE id = ?3",
            params![name, branch, task],
        )?;
        transaction.commit()?;

        Ok(())
    }

    /// Records that the task's orchestrator understood its brief.
    pub fn confirm_task(&self, id: TaskId) -> Result<(), Error> {
        self.connection.execute(
            "UPDATE tasks SET briefed = 1 WHERE id = ?1",
            params![to_row(id.0)?],
        )?;

        Ok(())
    }

    /// Records the fingerprint of the Merged diff the user approved. A new approval
    /// counts again.
    pub fn set_approved(&self, task: TaskId, fingerprint: u64) -> Result<(), Error> {
        let stored = i64::from_ne_bytes(fingerprint.to_ne_bytes());

        self.connection.execute(
            "UPDATE tasks SET approved = ?1, approval_stale = 0 WHERE id = ?2",
            params![stored, to_row(task.0)?],
        )?;

        Ok(())
    }

    /// Marks the approval with this fingerprint as outdated. Returns false when the task
    /// was approved again meanwhile or is marked already.
    pub fn set_approval_stale(&self, task: TaskId, fingerprint: u64) -> Result<bool, Error> {
        let stored = i64::from_ne_bytes(fingerprint.to_ne_bytes());

        let changed = self.connection.execute(
            "UPDATE tasks SET approval_stale = 1
             WHERE id = ?1 AND approved = ?2 AND approval_stale = 0",
            params![to_row(task.0)?, stored],
        )?;

        Ok(changed > 0)
    }

    /// Keeps the story as the task's only one.
    pub fn set_story(&self, story: &NewStory<'_>) -> Result<(), Error> {
        let fingerprint = i64::from_ne_bytes(story.fingerprint.to_ne_bytes());

        self.connection.execute(
            "INSERT OR REPLACE INTO stories
                 (task, commit_sha, fingerprint, json, agent, posted_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                to_row(story.task.0)?,
                story.commit,
                fingerprint,
                story.json,
                to_row(story.agent.0)?,
                now_millis(),
            ],
        )?;

        Ok(())
    }

    /// Moves the story of the task to `commit`, with its json and fingerprint, when it is
    /// still the one that was read: same commit and same json. False when it is not.
    pub fn move_story(
        &self,
        task: TaskId,
        (old_commit, old_json): (&str, &str),
        commit: &str,
        fingerprint: u64,
        json: &str,
    ) -> Result<bool, Error> {
        let fingerprint = i64::from_ne_bytes(fingerprint.to_ne_bytes());

        let changed = self.connection.execute(
            "UPDATE stories SET commit_sha = ?1, fingerprint = ?2, json = ?3
             WHERE task = ?4 AND commit_sha = ?5 AND json = ?6",
            params![
                commit,
                fingerprint,
                json,
                to_row(task.0)?,
                old_commit,
                old_json,
            ],
        )?;

        Ok(changed == 1)
    }

    /// The story of a task.
    pub fn story(&self, task: TaskId) -> Result<Option<StoredStory>, Error> {
        let stored = self
            .connection
            .query_row(
                "SELECT commit_sha, fingerprint, json, agent, posted_at
                 FROM stories WHERE task = ?1",
                params![to_row(task.0)?],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<i64>>(3)?,
                        row.get::<_, i64>(4)?,
                    ))
                },
            )
            .optional()?;

        stored
            .map(|(commit, fingerprint, json, agent, posted_at)| {
                Ok(StoredStory {
                    task,
                    commit,
                    fingerprint: u64::from_ne_bytes(fingerprint.to_ne_bytes()),
                    json,
                    agent: agent.map(|id| AgentId(id.unsigned_abs())),
                    posted_at: from_row(posted_at)?,
                })
            })
            .transpose()
    }

    /// The steps of the task's story marked reviewed, by step id.
    pub fn story_marks(&self, task: TaskId) -> Result<Vec<StoryMark>, Error> {
        let mut statement = self
            .connection
            .prepare("SELECT step, digest FROM story_marks WHERE task = ?1 ORDER BY step")?;
        let rows = statement.query_map(params![to_row(task.0)?], |row| {
            let digest: i64 = row.get(1)?;

            Ok(StoryMark {
                step: row.get(0)?,
                digest: u64::from_ne_bytes(digest.to_ne_bytes()),
            })
        })?;

        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Marks the step reviewed with this digest, or clears its mark.
    pub fn set_story_mark(
        &self,
        task: TaskId,
        step: &str,
        digest: u64,
        reviewed: bool,
    ) -> Result<(), Error> {
        let task = to_row(task.0)?;

        if reviewed {
            self.connection.execute(
                "INSERT OR REPLACE INTO story_marks (task, step, digest) VALUES (?1, ?2, ?3)",
                params![task, step, i64::from_ne_bytes(digest.to_ne_bytes())],
            )?;
        } else {
            self.connection.execute(
                "DELETE FROM story_marks WHERE task = ?1 AND step = ?2",
                params![task, step],
            )?;
        }

        Ok(())
    }

    /// The findings of the task's story marked as not an issue, sorted.
    pub fn dismissed_findings(&self, task: TaskId) -> Result<Vec<String>, Error> {
        let mut statement = self
            .connection
            .prepare("SELECT finding FROM story_dismissals WHERE task = ?1 ORDER BY finding")?;
        let rows = statement.query_map(params![to_row(task.0)?], |row| row.get(0))?;

        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Marks the finding as not an issue, or clears the mark.
    pub fn set_finding_dismissed(
        &self,
        task: TaskId,
        finding: &str,
        dismissed: bool,
    ) -> Result<(), Error> {
        let task = to_row(task.0)?;

        if dismissed {
            self.connection.execute(
                "INSERT OR IGNORE INTO story_dismissals (task, finding) VALUES (?1, ?2)",
                params![task, finding],
            )?;
        } else {
            self.connection.execute(
                "DELETE FROM story_dismissals WHERE task = ?1 AND finding = ?2",
                params![task, finding],
            )?;
        }

        Ok(())
    }

    /// The viewed and folded marks of a task.
    pub fn review_marks(&self, task: TaskId) -> Result<Vec<ReviewMark>, Error> {
        let mut statement = self.connection.prepare(
            "SELECT worktree, path, viewed, folded FROM review_marks WHERE task = ?1
             ORDER BY worktree, path",
        )?;
        let rows = statement.query_map(params![to_row(task.0)?], |row| {
            let worktree: Vec<u8> = row.get(0)?;
            let path: Vec<u8> = row.get(1)?;
            let viewed: Option<i64> = row.get(2)?;
            let folded: Option<i64> = row.get(3)?;

            Ok(ReviewMark {
                worktree: PathBuf::from(OsStr::from_bytes(&worktree)),
                path: PathBuf::from(OsStr::from_bytes(&path)),
                viewed: viewed.map(|stored| u64::from_ne_bytes(stored.to_ne_bytes())),
                folded: folded.map(|stored| u64::from_ne_bytes(stored.to_ne_bytes())),
            })
        })?;

        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Replaces the marks of a task. A mark with nothing set is not kept.
    pub fn set_review_marks(&mut self, task: TaskId, marks: &[ReviewMark]) -> Result<(), Error> {
        let task = to_row(task.0)?;
        let transaction = self.connection.transaction()?;

        transaction.execute("DELETE FROM review_marks WHERE task = ?1", params![task])?;
        for mark in marks
            .iter()
            .filter(|mark| mark.viewed.is_some() || mark.folded.is_some())
        {
            transaction.execute(
                "INSERT OR REPLACE INTO review_marks (task, worktree, path, viewed, folded)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    task,
                    mark.worktree.as_os_str().as_bytes(),
                    mark.path.as_os_str().as_bytes(),
                    mark.viewed
                        .map(|digest| i64::from_ne_bytes(digest.to_ne_bytes())),
                    mark.folded
                        .map(|digest| i64::from_ne_bytes(digest.to_ne_bytes())),
                ],
            )?;
        }

        transaction.commit()?;

        Ok(())
    }

    /// Records the pull request made from the task branch, and whether the task closes
    /// once it is merged.
    pub fn set_pull_request(
        &self,
        task: TaskId,
        link: &PrLink,
        close_after_merge: bool,
    ) -> Result<(), Error> {
        self.connection.execute(
            "UPDATE tasks SET pr_number = ?1, pr_url = ?2, pr_head = ?3, close_after_merge = ?4
             WHERE id = ?5",
            params![
                to_row(link.number)?,
                link.url,
                link.head,
                close_after_merge,
                to_row(task.0)?
            ],
        )?;

        Ok(())
    }

    /// Records the commit last pushed to the task's pull request.
    pub fn set_pull_request_head(&self, task: TaskId, head: &str) -> Result<(), Error> {
        self.connection.execute(
            "UPDATE tasks SET pr_head = ?1 WHERE id = ?2 AND pr_number IS NOT NULL",
            params![head, to_row(task.0)?],
        )?;

        Ok(())
    }

    pub fn set_close_after_merge(&self, task: TaskId, close: bool) -> Result<(), Error> {
        self.connection.execute(
            "UPDATE tasks SET close_after_merge = ?1 WHERE id = ?2",
            params![close, to_row(task.0)?],
        )?;

        Ok(())
    }

    /// Records that closing the task began, so a crash or a failure half way is found
    /// again. Keeps the first time when called twice.
    pub fn begin_closing(&self, task: TaskId) -> Result<(), Error> {
        self.connection.execute(
            "UPDATE tasks SET closing_at = ?1 WHERE id = ?2 AND closing_at IS NULL",
            params![now_millis(), to_row(task.0)?],
        )?;

        Ok(())
    }

    /// Tasks whose close began and did not finish.
    pub fn closing_tasks(&self) -> Result<Vec<TaskId>, Error> {
        let mut statement = self.connection.prepare(
            "SELECT id FROM tasks WHERE closing_at IS NOT NULL AND closed_at IS NULL ORDER BY id",
        )?;
        let rows = statement.query_map([], |row| row.get::<_, i64>(0))?;

        Ok(rows
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .map(|id| TaskId(id.unsigned_abs()))
            .collect())
    }

    /// Closes the task and ends every agent of it that is not `Stopped` yet. Returns
    /// the agents it changed.
    pub fn close_task(&self, task: TaskId) -> Result<Vec<AgentInfo>, Error> {
        self.connection.execute(
            "UPDATE tasks SET closed_at = ?1 WHERE id = ?2 AND closed_at IS NULL",
            params![now_millis(), to_row(task.0)?],
        )?;
        self.connection.execute(
            "DELETE FROM review_marks WHERE task = ?1",
            params![to_row(task.0)?],
        )?;
        self.connection.execute(
            "DELETE FROM stories WHERE task = ?1",
            params![to_row(task.0)?],
        )?;
        self.connection.execute(
            "DELETE FROM story_marks WHERE task = ?1",
            params![to_row(task.0)?],
        )?;
        self.connection.execute(
            "DELETE FROM story_dismissals WHERE task = ?1",
            params![to_row(task.0)?],
        )?;

        let mut changed = Vec::new();
        for mut agent in self.list_agents(task)? {
            if agent.lifecycle == AgentLifecycle::Stopped {
                continue;
            }

            agent.terminal = None;
            agent.lifecycle = AgentLifecycle::Stopped;
            agent.revision += 1;
            agent.ended_at.get_or_insert(from_row(now_millis())?);

            self.save_agent(&agent)?;
            changed.push(agent);
        }

        Ok(changed)
    }

    /// Records the Start orchestrator that made the task.
    pub fn set_task_created_by(&self, task: TaskId, agent: AgentId) -> Result<(), Error> {
        self.connection.execute(
            "UPDATE tasks SET created_by = ?1 WHERE id = ?2",
            params![to_row(agent.0)?, to_row(task.0)?],
        )?;

        Ok(())
    }

    /// Removes a task that never started.
    pub fn delete_task(&self, id: TaskId) -> Result<(), Error> {
        self.connection.execute(
            "DELETE FROM review_marks WHERE task = ?1",
            params![to_row(id.0)?],
        )?;
        self.connection.execute(
            "DELETE FROM stories WHERE task = ?1",
            params![to_row(id.0)?],
        )?;
        self.connection.execute(
            "DELETE FROM story_marks WHERE task = ?1",
            params![to_row(id.0)?],
        )?;
        self.connection.execute(
            "DELETE FROM story_dismissals WHERE task = ?1",
            params![to_row(id.0)?],
        )?;
        self.connection
            .execute("DELETE FROM tasks WHERE id = ?1", params![to_row(id.0)?])?;

        Ok(())
    }

    /// Removes an agent that never started, with its messages.
    pub fn delete_agent(&self, id: AgentId) -> Result<(), Error> {
        let id = to_row(id.0)?;

        self.connection.execute(
            "DELETE FROM messages WHERE to_agent = ?1 OR from_agent = ?1",
            params![id],
        )?;
        self.connection
            .execute("DELETE FROM agents WHERE id = ?1", params![id])?;

        Ok(())
    }

    /// Written before the agent's process starts (ADR 0005).
    pub fn add_agent(&self, agent: &NewAgent<'_>) -> Result<AgentInfo, Error> {
        let status = AgentStatus::Unknown;
        let lifecycle = AgentLifecycle::Starting;

        let task = agent.task.map(|task| to_row(task.0)).transpose()?;
        let created_at = now_millis();

        self.connection.execute(
            "INSERT INTO agents (project, task, role, kind, model, session_id, status, lifecycle,
                 created_at, name, worktree, branch, ports, story_writer)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                to_row(agent.project.0)?,
                task,
                to_json(&agent.role)?,
                to_json(&agent.kind)?,
                agent.model,
                agent.session_id,
                to_json(&status)?,
                to_json(&lifecycle)?,
                created_at,
                agent.name,
                agent.worktree.to_string_lossy(),
                agent.branch,
                join_ports(agent.ports),
                agent.story_writer,
            ],
        )?;

        Ok(AgentInfo {
            id: AgentId(from_row(self.connection.last_insert_rowid())?),
            project: agent.project,
            task: agent.task,
            role: agent.role,
            kind: agent.kind,
            model: agent.model.to_owned(),
            name: agent.name.to_owned(),
            worktree: agent.worktree.to_owned(),
            branch: agent.branch.to_owned(),
            terminal: None,
            status,
            message: None,
            lifecycle,
            revision: 0,
            created_at: from_row(created_at)?,
            started_at: None,
            ended_at: None,
            story_writer: agent.story_writer,
        })
    }

    /// The commit a worker branched from, to measure its changes against.
    pub fn base_commit(&self, id: AgentId) -> Result<Option<String>, Error> {
        let commit: Option<Option<String>> = self
            .connection
            .query_row(
                "SELECT base_commit FROM agents WHERE id = ?1",
                params![to_row(id.0)?],
                |row| row.get(0),
            )
            .optional()?;

        Ok(commit.flatten())
    }

    pub fn set_base_commit(&self, id: AgentId, commit: &str) -> Result<(), Error> {
        self.connection.execute(
            "UPDATE agents SET base_commit = ?1 WHERE id = ?2",
            params![commit, to_row(id.0)?],
        )?;

        Ok(())
    }

    pub fn agent(&self, id: AgentId) -> Result<Option<StoredAgent>, Error> {
        Ok(self
            .connection
            .query_row(
                &format!("{AGENT_COLUMNS} WHERE id = ?1"),
                params![to_row(id.0)?],
                agent_from_row,
            )
            .optional()?)
    }

    /// The project's Start orchestrator while its process starts or runs.
    pub fn start_agent(&self, project: ProjectId) -> Result<Option<AgentInfo>, Error> {
        self.project_agent(project, AgentRole::StartOrchestrator)
    }

    /// The project's task-less agent of `role` while its process starts or runs.
    pub fn project_agent(
        &self,
        project: ProjectId,
        role: AgentRole,
    ) -> Result<Option<AgentInfo>, Error> {
        let alive = [
            to_json(&AgentLifecycle::Starting)?,
            to_json(&AgentLifecycle::Running)?,
        ];

        Ok(self
            .connection
            .query_row(
                &format!(
                    "{AGENT_COLUMNS} WHERE project = ?1 AND role = ?2 AND lifecycle IN (?3, ?4)
                     ORDER BY id DESC LIMIT 1"
                ),
                params![to_row(project.0)?, to_json(&role)?, alive[0], alive[1]],
                agent_from_row,
            )
            .optional()?
            .map(|stored| stored.info))
    }

    /// The ports the agent reserved; empty for an agent that reserved none.
    pub fn agent_ports(&self, id: AgentId) -> Result<Vec<u16>, Error> {
        let ports: Option<String> = self
            .connection
            .query_row(
                "SELECT ports FROM agents WHERE id = ?1",
                params![to_row(id.0)?],
                |row| row.get(0),
            )
            .optional()?;

        Ok(ports
            .iter()
            .flat_map(|ports| ports.split(','))
            .filter_map(|port| port.parse().ok())
            .collect())
    }

    pub fn list_agents(&self, task: TaskId) -> Result<Vec<AgentInfo>, Error> {
        let mut statement = self
            .connection
            .prepare(&format!("{AGENT_COLUMNS} WHERE task = ?1 ORDER BY id"))?;
        let rows = statement.query_map(params![to_row(task.0)?], agent_from_row)?;

        rows.map(|row| row.map(|stored| stored.info).map_err(Error::from))
            .collect()
    }

    /// Saves what changes while an agent runs: terminal, status, message, lifecycle,
    /// end time and revision. The caller raises the revision first.
    pub fn save_agent(&self, agent: &AgentInfo) -> Result<(), Error> {
        let terminal = agent
            .terminal
            .map(|terminal| to_row(terminal.0))
            .transpose()?;

        self.connection.execute(
            "UPDATE agents SET terminal = ?1, status = ?2, message = ?3, lifecycle = ?4,
                 revision = ?5, ended_at = ?6, started_at = ?7
             WHERE id = ?8",
            params![
                terminal,
                to_json(&agent.status)?,
                agent.message,
                to_json(&agent.lifecycle)?,
                to_row(agent.revision)?,
                agent.ended_at.map(to_row).transpose()?,
                agent.started_at.map(to_row).transpose()?,
                to_row(agent.id.0)?
            ],
        )?;

        Ok(())
    }

    pub fn set_agent_session(&self, id: AgentId, session_id: &str) -> Result<(), Error> {
        self.connection.execute(
            "UPDATE agents SET session_id = ?1 WHERE id = ?2",
            params![session_id, to_row(id.0)?],
        )?;

        Ok(())
    }

    /// Marks the session as real: the agent reported it in a hook.
    pub fn confirm_agent_session(&self, id: AgentId) -> Result<(), Error> {
        self.connection.execute(
            "UPDATE agents SET session_confirmed = 1 WHERE id = ?1",
            params![to_row(id.0)?],
        )?;

        Ok(())
    }

    /// Terminals never outlive a daemon run, so an agent that still looks alive lost
    /// its process in a crash. It can resume when its session is confirmed.
    pub fn recover_agents(&self) -> Result<(), Error> {
        let mut statement = self
            .connection
            .prepare(&format!("{AGENT_COLUMNS} WHERE lifecycle IN (?1, ?2)"))?;
        let alive = [
            to_json(&AgentLifecycle::Starting)?,
            to_json(&AgentLifecycle::Running)?,
        ];
        let rows = statement.query_map(params![alive[0], alive[1]], agent_from_row)?;
        let stored: Vec<StoredAgent> = rows.collect::<rusqlite::Result<_>>()?;

        let closing = self.closing_tasks()?;

        for mut agent in stored {
            let task_closed = match agent.info.task {
                Some(task) => self.task(task)?.is_none() || closing.contains(&task),
                None => false,
            };

            agent.info.terminal = None;
            agent.info.lifecycle =
                if !task_closed && agent.session_id.is_some() && agent.session_confirmed {
                    AgentLifecycle::Resumable
                } else {
                    AgentLifecycle::Stopped
                };
            if matches!(
                agent.info.status,
                AgentStatus::Working | AgentStatus::Blocked(_)
            ) {
                agent.info.status = AgentStatus::Unknown;
                agent.info.message = None;
            }
            agent.info.revision += 1;
            agent.info.ended_at = Some(from_row(now_millis())?);

            self.save_agent(&agent.info)?;
        }

        Ok(())
    }

    /// Records a message. One that `delivered` already got another way is stored as read.
    pub fn add_message(&self, message: &NewMessage<'_>) -> Result<MessageInfo, Error> {
        let sent_at = now_millis();
        let task = message.task.map(|task| to_row(task.0)).transpose()?;
        let from = message.from.map(|agent| to_row(agent.0)).transpose()?;
        let delivered_at = message.delivered.then_some(sent_at);

        self.connection.execute(
            "INSERT INTO messages (project, task, from_agent, to_agent, kind, text, sent_at,
                 delivered_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                to_row(message.project.0)?,
                task,
                from,
                to_row(message.to.0)?,
                to_json(&message.kind)?,
                message.text,
                sent_at,
                delivered_at,
            ],
        )?;

        Ok(MessageInfo {
            id: MessageId(from_row(self.connection.last_insert_rowid())?),
            project: message.project,
            task: message.task,
            from: message.from,
            to: message.to,
            kind: message.kind,
            text: message.text.to_owned(),
            sent_at: from_row(sent_at)?,
            delivered_at: delivered_at.map(from_row).transpose()?,
        })
    }

    /// The text of the first `Brief` message that `agent` got in `task`.
    pub fn first_brief(&self, task: TaskId, agent: AgentId) -> Result<Option<String>, Error> {
        Ok(self
            .connection
            .query_row(
                "SELECT text FROM messages WHERE task = ?1 AND to_agent = ?2 AND kind = ?3
                 ORDER BY id LIMIT 1",
                params![
                    to_row(task.0)?,
                    to_row(agent.0)?,
                    to_json(&MessageKind::Brief)?
                ],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// The newest `limit` messages of a task, or of the project's Start orchestrator
    /// when `task` is `None`. Oldest first.
    pub fn list_messages(
        &self,
        project: ProjectId,
        task: Option<TaskId>,
        limit: usize,
    ) -> Result<Vec<MessageInfo>, Error> {
        let mut statement = self.connection.prepare(
            "SELECT id, project, task, from_agent, to_agent, kind, text, sent_at, delivered_at
             FROM messages WHERE project = ?1 AND task IS ?2
             ORDER BY id DESC LIMIT ?3",
        )?;
        let task = task.map(|task| to_row(task.0)).transpose()?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = statement.query_map(params![to_row(project.0)?, task, limit], |row| {
            let id: i64 = row.get(0)?;
            let project: i64 = row.get(1)?;
            let task: Option<i64> = row.get(2)?;
            let from: Option<i64> = row.get(3)?;
            let to: i64 = row.get(4)?;
            let sent_at: i64 = row.get(7)?;
            let delivered_at: Option<i64> = row.get(8)?;

            Ok(MessageInfo {
                id: MessageId(id.unsigned_abs()),
                project: ProjectId(project.unsigned_abs()),
                task: task.map(|task| TaskId(task.unsigned_abs())),
                from: from.map(|agent| AgentId(agent.unsigned_abs())),
                to: AgentId(to.unsigned_abs()),
                kind: json_column(row, 5)?,
                text: row.get(6)?,
                sent_at: sent_at.unsigned_abs(),
                delivered_at: delivered_at.map(i64::unsigned_abs),
            })
        })?;

        let mut messages: Vec<MessageInfo> = rows.collect::<rusqlite::Result<_>>()?;
        messages.reverse();

        Ok(messages)
    }

    /// Records a comment, with the state the caller decided on.
    pub fn add_comment(
        &self,
        comment: &NewComment,
        state: CommentState,
    ) -> Result<ReviewComment, Error> {
        let created_at = now_millis();

        // A step comment has no line: the line columns are NOT NULL, so they get
        // placeholders that are never read back.
        let (line, step) = match &comment.anchor {
            CommentAnchor::Line(line) => (line.clone(), None),
            CommentAnchor::Step(step) => (
                LineAnchor {
                    worktree: PathBuf::new(),
                    path: PathBuf::new(),
                    side: DiffSide::New,
                    line: 0,
                    text: String::new(),
                    before: None,
                    after: None,
                },
                Some(to_json(step)?),
            ),
        };

        self.connection.execute(
            "INSERT INTO comments (task, parent, source, worktree, path, side, line, anchor_text,
                 before_text, after_text, body, state, created_at, step_anchor)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                to_row(comment.task.0)?,
                comment.parent.map(|parent| to_row(parent.0)).transpose()?,
                to_json(&comment.source)?,
                line.worktree.as_os_str().as_bytes(),
                line.path.as_os_str().as_bytes(),
                to_json(&line.side)?,
                line.line,
                line.text,
                line.before,
                line.after,
                comment.body,
                to_json(&state)?,
                created_at,
                step,
            ],
        )?;

        let id = CommentId(from_row(self.connection.last_insert_rowid())?);

        self.comment(id)?
            .ok_or_else(|| Error::Invalid(format!("comment {} vanished", id.0)))
    }

    pub fn comment(&self, id: CommentId) -> Result<Option<ReviewComment>, Error> {
        Ok(self
            .connection
            .query_row(
                &format!("{COMMENT_COLUMNS} WHERE comments.id = ?1"),
                params![to_row(id.0)?],
                comment_from_row,
            )
            .optional()?)
    }

    /// The comments of an open task, oldest first. A closed task has none.
    pub fn task_comments(&self, task: TaskId) -> Result<Vec<ReviewComment>, Error> {
        let mut statement = self.connection.prepare(&format!(
            "{COMMENT_COLUMNS} WHERE comments.task = ?1
             AND EXISTS (SELECT 1 FROM tasks WHERE tasks.id = comments.task AND closed_at IS NULL)
             ORDER BY comments.id"
        ))?;
        let rows = statement.query_map(params![to_row(task.0)?], comment_from_row)?;

        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The comments that the messages carry, message by message. Comments of a closed
    /// task are left out.
    pub fn comments_in_messages(
        &self,
        messages: &[MessageId],
    ) -> Result<Vec<ReviewComment>, Error> {
        let mut statement = self.connection.prepare(&format!(
            "{COMMENT_COLUMNS} WHERE comments.message = ?1
             AND EXISTS (SELECT 1 FROM tasks WHERE tasks.id = comments.task AND closed_at IS NULL)
             ORDER BY comments.id"
        ))?;

        let mut comments = Vec::new();
        for message in messages {
            let rows = statement.query_map(params![to_row(message.0)?], comment_from_row)?;
            for row in rows {
                comments.push(row?);
            }
        }

        Ok(comments)
    }

    /// Where the anchored line is now, and whether it is gone.
    pub fn set_comment_anchor(
        &self,
        id: CommentId,
        line: u32,
        outdated: bool,
    ) -> Result<(), Error> {
        self.connection.execute(
            "UPDATE comments SET line = ?1, outdated = ?2 WHERE id = ?3",
            params![line, outdated, to_row(id.0)?],
        )?;

        Ok(())
    }

    /// Marks a pending comment as sent in `message`, about the worker that owned its file.
    pub fn mark_comment_sent(
        &self,
        id: CommentId,
        to: Option<AgentId>,
        message: MessageId,
    ) -> Result<ReviewComment, Error> {
        self.connection.execute(
            "UPDATE comments SET state = ?1, to_agent = ?2, sent_at = ?3, message = ?4
             WHERE id = ?5",
            params![
                to_json(&CommentState::Sent)?,
                to.map(|agent| to_row(agent.0)).transpose()?,
                now_millis(),
                to_row(message.0)?,
                to_row(id.0)?,
            ],
        )?;

        self.comment(id)?
            .ok_or_else(|| Error::Invalid(format!("no comment with id {}", id.0)))
    }

    pub fn set_comment_state(&self, id: CommentId, state: CommentState) -> Result<(), Error> {
        self.connection.execute(
            "UPDATE comments SET state = ?1 WHERE id = ?2",
            params![to_json(&state)?, to_row(id.0)?],
        )?;

        Ok(())
    }

    /// Deletes a comment with its replies. Returns every id it deleted, replies first.
    pub fn delete_comment(&self, id: CommentId) -> Result<Vec<CommentId>, Error> {
        let row = to_row(id.0)?;

        let mut statement = self
            .connection
            .prepare("SELECT id FROM comments WHERE parent = ?1 ORDER BY id")?;
        let mut deleted: Vec<CommentId> = statement
            .query_map(params![row], |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .map(|reply| CommentId(reply.unsigned_abs()))
            .collect();
        deleted.push(id);

        self.connection.execute(
            "DELETE FROM comments WHERE parent = ?1 OR id = ?1",
            params![row],
        )?;

        Ok(deleted)
    }

    pub fn has_unread(&self, agent: AgentId) -> Result<bool, Error> {
        Ok(self.connection.query_row(
            "SELECT EXISTS (SELECT 1 FROM messages WHERE to_agent = ?1 AND delivered_at IS NULL)",
            params![to_row(agent.0)?],
            |row| row.get(0),
        )?)
    }

    /// The agent's unread messages, oldest first. Nothing is marked.
    pub fn unread(&self, agent: AgentId) -> Result<Vec<InboxMessage>, Error> {
        let mut statement = self.connection.prepare(
            "SELECT messages.id, messages.from_agent, sender.name, messages.kind, messages.text,
                 messages.sent_at
             FROM messages LEFT JOIN agents AS sender ON sender.id = messages.from_agent
             WHERE messages.to_agent = ?1 AND messages.delivered_at IS NULL
             ORDER BY messages.id",
        )?;
        let rows = statement.query_map(params![to_row(agent.0)?], |row| {
            let id: i64 = row.get(0)?;
            let from: Option<i64> = row.get(1)?;
            let from_name: Option<String> = row.get(2)?;
            let sent_at: i64 = row.get(5)?;

            Ok(InboxMessage {
                id: MessageId(id.unsigned_abs()),
                from: from.map(|agent| AgentId(agent.unsigned_abs())),
                from_name: from_name.unwrap_or_else(|| "swarm".to_owned()),
                kind: json_column(row, 3)?,
                text: row.get(4)?,
                sent_at: sent_at.unsigned_abs(),
            })
        })?;

        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Marks messages as delivered, all with one time. Messages that already count as
    /// delivered stay as they are and are left out of the result.
    pub fn mark_delivered(&self, messages: &[MessageId]) -> Result<Delivery, Error> {
        let now = now_millis();
        let mut ids = Vec::new();

        for message in messages {
            let changed = self.connection.execute(
                "UPDATE messages SET delivered_at = ?1 WHERE id = ?2 AND delivered_at IS NULL",
                params![now, to_row(message.0)?],
            )?;
            if changed > 0 {
                ids.push(*message);
            }
        }

        Ok(Delivery {
            ids,
            delivered_at: from_row(now)?,
        })
    }

    /// Takes the agent's unread messages, oldest first, and marks them delivered.
    pub fn take_unread(&self, agent: AgentId) -> Result<(Vec<InboxMessage>, Delivery), Error> {
        let messages = self.unread(agent)?;
        let ids: Vec<MessageId> = messages.iter().map(|message| message.id).collect();
        let delivery = self.mark_delivered(&ids)?;

        Ok((messages, delivery))
    }

    pub fn set_setup_terminal(
        &self,
        task: TaskId,
        terminal: Option<TerminalId>,
    ) -> Result<(), Error> {
        let terminal = terminal.map(|terminal| to_row(terminal.0)).transpose()?;

        self.connection.execute(
            "UPDATE tasks SET setup_terminal = ?1 WHERE id = ?2",
            params![terminal, to_row(task.0)?],
        )?;

        Ok(())
    }

    /// Records how the setup script ended and clears its terminal.
    pub fn finish_setup(&self, task: TaskId, exit: Option<&ExitStatus>) -> Result<(), Error> {
        let exit = exit.map(serde_json::to_string).transpose()?;

        self.connection.execute(
            "UPDATE tasks SET setup_terminal = NULL, setup_exit = ?1 WHERE id = ?2",
            params![exit, to_row(task.0)?],
        )?;

        Ok(())
    }

    /// How many tasks are open, in every project.
    pub fn open_task_count(&self) -> Result<u32, Error> {
        let count: i64 = self.connection.query_row(
            "SELECT COUNT(*) FROM tasks WHERE closed_at IS NULL",
            [],
            |row| row.get(0),
        )?;

        u32::try_from(count).map_err(|_| Error::Invalid(format!("task count {count} is invalid")))
    }

    /// Records that the user asked Swarm to merge pull request `number` of the task.
    pub fn request_merge(&self, task: TaskId, number: u64) -> Result<(), Error> {
        self.connection.execute(
            "UPDATE tasks SET merge_requested_pr = ?1 WHERE id = ?2",
            params![to_row(number)?, to_row(task.0)?],
        )?;

        Ok(())
    }

    /// Whether the user asked Swarm to merge pull request `number` of the task.
    pub fn merge_requested(&self, task: TaskId, number: u64) -> Result<bool, Error> {
        let found: i64 = self.connection.query_row(
            "SELECT COUNT(*) FROM tasks WHERE id = ?1 AND merge_requested_pr = ?2",
            params![to_row(task.0)?, to_row(number)?],
            |row| row.get(0),
        )?;

        Ok(found > 0)
    }

    /// Records that the task's pull request merged through Swarm. Returns false when the
    /// task was counted before.
    pub fn record_merge(&self, task: TaskId) -> Result<bool, Error> {
        let inserted = self.connection.execute(
            "INSERT OR IGNORE INTO merges (task, merged_at) VALUES (?1, ?2)",
            params![to_row(task.0)?, now_millis()],
        )?;

        Ok(inserted > 0)
    }

    /// How many pull requests merged through Swarm, ever.
    pub fn merge_count(&self) -> Result<u64, Error> {
        let count: i64 = self
            .connection
            .query_row("SELECT COUNT(*) FROM merges", [], |row| row.get(0))?;

        from_row(count)
    }

    /// When the hundredth merge happened, in milliseconds since the Unix epoch. `None`
    /// until there are a hundred.
    pub fn hundredth_merge_at(&self) -> Result<Option<u64>, Error> {
        let at: Option<i64> = self
            .connection
            .query_row(
                "SELECT merged_at FROM merges ORDER BY id LIMIT 1 OFFSET ?1",
                params![to_row(QUEEN_MERGES - 1)?],
                |row| row.get(0),
            )
            .optional()?;

        at.map(from_row).transpose()
    }

    /// The creatures the user caught, the first caught first.
    pub fn catches(&self) -> Result<Vec<Catch>, Error> {
        let mut statement = self.connection.prepare(
            "SELECT creature, first_caught_at, count FROM catches
             ORDER BY first_caught_at, creature",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;

        let mut catches = Vec::new();
        for row in rows {
            let (creature, first_caught_at, count) = row?;

            catches.push(Catch {
                creature,
                first_caught_at: from_row(first_caught_at)?,
                count: u32::try_from(count)
                    .map_err(|_| Error::Invalid(format!("catch count {count} is out of range")))?,
            });
        }

        Ok(catches)
    }

    /// Records one more catch of the creature and returns the row after it. The first catch
    /// sets the time and a count of 1.
    pub fn record_catch(&self, creature: &str) -> Result<Catch, Error> {
        self.connection.execute(
            "INSERT INTO catches (creature, first_caught_at, count) VALUES (?1, ?2, 1)
             ON CONFLICT (creature) DO UPDATE SET count = count + 1",
            params![creature, now_millis()],
        )?;

        self.catches()?
            .into_iter()
            .find(|catch| catch.creature == creature)
            .ok_or_else(|| Error::Invalid(format!("the catch of {creature} was not saved")))
    }

    /// Records that a creature came at `at`, in milliseconds since the Unix epoch. Visits
    /// more than 24 hours older than this one are forgotten.
    pub fn record_visit(&self, at: u64) -> Result<(), Error> {
        let day = 24 * 60 * 60 * 1000;

        self.connection.execute(
            "INSERT OR IGNORE INTO creature_visits (started_at) VALUES (?1)",
            params![to_row(at)?],
        )?;
        self.connection.execute(
            "DELETE FROM creature_visits WHERE started_at < ?1",
            params![to_row(at.saturating_sub(day))?],
        )?;

        Ok(())
    }

    /// When the creatures came since `since`, the first first.
    pub fn visits_since(&self, since: u64) -> Result<Vec<u64>, Error> {
        let mut statement = self.connection.prepare(
            "SELECT started_at FROM creature_visits WHERE started_at >= ?1 ORDER BY started_at",
        )?;
        let rows = statement.query_map(params![to_row(since)?], |row| row.get::<_, i64>(0))?;

        rows.map(|row| from_row(row?)).collect()
    }

    /// The ports of every task and every worker that has not stopped, in every project.
    pub fn all_task_ports(&self) -> Result<Vec<u16>, Error> {
        let mut statement = self.connection.prepare(
            "SELECT ports FROM tasks WHERE closed_at IS NULL
             UNION ALL
             SELECT ports FROM agents WHERE lifecycle != ?1
                 AND (task IS NULL OR task NOT IN (SELECT id FROM tasks WHERE closed_at IS NOT NULL))",
        )?;
        let stopped = to_json(&AgentLifecycle::Stopped)?;
        let rows = statement.query_map(params![stopped], |row| row.get::<_, String>(0))?;

        let mut ports = Vec::new();
        for row in rows {
            ports.extend(row?.split(',').filter_map(|port| port.parse::<u16>().ok()));
        }

        Ok(ports)
    }

    /// Terminals never outlive a daemon run, so no setup script can still be running
    /// when the daemon starts.
    pub fn clear_setup_terminals(&self) -> Result<(), Error> {
        self.connection
            .execute("UPDATE tasks SET setup_terminal = NULL", [])?;

        Ok(())
    }
}

const AGENT_COLUMNS: &str = "SELECT id, project, task, role, kind, model, session_id, terminal,
    status, message, lifecycle, revision, session_confirmed, name, worktree, branch,
    created_at, ended_at, started_at, story_writer FROM agents";

fn agent_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredAgent> {
    let id: i64 = row.get(0)?;
    let project: i64 = row.get(1)?;
    let task: Option<i64> = row.get(2)?;
    let terminal: Option<i64> = row.get(7)?;
    let revision: i64 = row.get(11)?;
    let worktree: String = row.get(14)?;
    let created_at: i64 = row.get(16)?;
    let ended_at: Option<i64> = row.get(17)?;
    let started_at: Option<i64> = row.get(18)?;
    let story_writer: bool = row.get(19)?;

    Ok(StoredAgent {
        info: AgentInfo {
            id: AgentId(id.unsigned_abs()),
            project: ProjectId(project.unsigned_abs()),
            task: task.map(|task| TaskId(task.unsigned_abs())),
            role: json_column(row, 3)?,
            kind: json_column(row, 4)?,
            model: row.get(5)?,
            name: row.get(13)?,
            worktree: PathBuf::from(worktree),
            branch: row.get(15)?,
            terminal: terminal.map(|terminal| TerminalId(terminal.unsigned_abs())),
            status: json_column(row, 8)?,
            message: row.get(9)?,
            lifecycle: json_column(row, 10)?,
            revision: revision.unsigned_abs(),
            created_at: created_at.unsigned_abs(),
            started_at: started_at.map(i64::unsigned_abs),
            ended_at: ended_at.map(i64::unsigned_abs),
            story_writer,
        },
        session_id: row.get(6)?,
        session_confirmed: row.get(12)?,
        story_writer,
    })
}

const TASK_COLUMNS: &str = "SELECT id, project, name, branch, base, worktree, ports,
    setup_terminal, setup_exit, created_by, briefed, approved, closed_at, pr_number, pr_url,
    close_after_merge, pr_head, pr_base, approval_stale, branch_source FROM tasks";

fn task_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TaskInfo> {
    let id: i64 = row.get(0)?;
    let project: i64 = row.get(1)?;
    let worktree: String = row.get(5)?;
    let ports: String = row.get(6)?;
    let setup_terminal: Option<i64> = row.get(7)?;
    let setup_exit: Option<String> = row.get(8)?;
    let created_by: Option<i64> = row.get(9)?;
    let approved: Option<i64> = row.get(11)?;
    let closed_at: Option<i64> = row.get(12)?;
    let pr_number: Option<i64> = row.get(13)?;
    let pr_url: Option<String> = row.get(14)?;
    let pr_head: Option<String> = row.get(16)?;
    let pr_base: Option<String> = row.get(17)?;
    let branch_source: String = row.get(19)?;

    Ok(TaskInfo {
        id: TaskId(id.unsigned_abs()),
        project: ProjectId(project.unsigned_abs()),
        name: row.get(2)?,
        branch: row.get(3)?,
        base: row.get(4)?,
        worktree: PathBuf::from(worktree),
        ports: ports
            .split(',')
            .filter_map(|port| port.parse().ok())
            .collect(),
        setup_terminal: setup_terminal.map(|id| TerminalId(id.unsigned_abs())),
        setup_exit: setup_exit.and_then(|json| serde_json::from_str(&json).ok()),
        agents: Vec::new(),
        created_by: created_by.map(|id| AgentId(id.unsigned_abs())),
        briefed: row.get(10)?,
        approved: approved.map(|stored| u64::from_ne_bytes(stored.to_ne_bytes())),
        approval_stale: row.get(18)?,
        closed: closed_at.is_some(),
        // Empty for a row from before the column existed; `Projects` fills it in.
        pr_base: pr_base.unwrap_or_default(),
        pull_request: pr_number.zip(pr_url).map(|(number, url)| PrLink {
            number: number.unsigned_abs(),
            url,
            head: pr_head.unwrap_or_default(),
        }),
        close_after_merge: row.get(15)?,
        branch_source: parse_branch_source(&branch_source),
    })
}

fn branch_source_name(source: BranchSource) -> &'static str {
    match source {
        BranchSource::Derived => "derived",
        BranchSource::Custom => "custom",
        BranchSource::Existing => "existing",
    }
}

fn parse_branch_source(name: &str) -> BranchSource {
    match name {
        "custom" => BranchSource::Custom,
        "existing" => BranchSource::Existing,
        _ => BranchSource::Derived,
    }
}

fn join_ports(ports: &[u16]) -> String {
    ports
        .iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

fn json_column<T: DeserializeOwned>(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<T> {
    let text: String = row.get(index)?;

    serde_json::from_str(&text).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

fn to_json<T: Serialize>(value: &T) -> Result<String, Error> {
    Ok(serde_json::to_string(value)?)
}

/// `delivered_at` comes from the message that carried the comment.
const COMMENT_COLUMNS: &str = "SELECT comments.id, comments.task, comments.parent,
    comments.source, comments.worktree, comments.path, comments.side, comments.line,
    comments.anchor_text, comments.before_text, comments.after_text, comments.body,
    comments.state, comments.to_agent, comments.outdated, comments.created_at,
    comments.sent_at, messages.delivered_at, comments.step_anchor
    FROM comments LEFT JOIN messages ON messages.id = comments.message";

fn comment_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ReviewComment> {
    let id: i64 = row.get(0)?;
    let task: i64 = row.get(1)?;
    let parent: Option<i64> = row.get(2)?;
    let worktree: Vec<u8> = row.get(4)?;
    let path: Vec<u8> = row.get(5)?;
    let to: Option<i64> = row.get(13)?;
    let created_at: i64 = row.get(15)?;
    let sent_at: Option<i64> = row.get(16)?;
    let delivered_at: Option<i64> = row.get(17)?;
    let step_anchor: Option<String> = row.get(18)?;

    let anchor = match step_anchor {
        Some(json) => CommentAnchor::Step(serde_json::from_str(&json).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                18,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?),
        None => CommentAnchor::Line(LineAnchor {
            worktree: PathBuf::from(OsStr::from_bytes(&worktree)),
            path: PathBuf::from(OsStr::from_bytes(&path)),
            side: json_column(row, 6)?,
            line: row.get(7)?,
            text: row.get(8)?,
            before: row.get(9)?,
            after: row.get(10)?,
        }),
    };

    Ok(ReviewComment {
        id: CommentId(id.unsigned_abs()),
        task: TaskId(task.unsigned_abs()),
        parent: parent.map(|parent| CommentId(parent.unsigned_abs())),
        source: json_column(row, 3)?,
        anchor,
        body: row.get(11)?,
        state: json_column(row, 12)?,
        to: to.map(|agent| AgentId(agent.unsigned_abs())),
        outdated: row.get(14)?,
        created_at: created_at.unsigned_abs(),
        sent_at: sent_at.map(i64::unsigned_abs),
        delivered_at: delivered_at.map(i64::unsigned_abs),
    })
}

fn project_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredProject> {
    let id: i64 = row.get(0)?;
    let path: String = row.get(1)?;

    Ok(StoredProject {
        id: ProjectId(id.unsigned_abs()),
        path: PathBuf::from(path),
        name: row.get(2)?,
    })
}

fn to_row(id: u64) -> Result<i64, Error> {
    i64::try_from(id).map_err(|_| Error::Invalid(format!("id {id} is too large")))
}

fn from_row(id: i64) -> Result<u64, Error> {
    u64::try_from(id).map_err(|_| Error::Invalid(format!("id {id} is negative")))
}

fn kind_name(kind: TerminalKind) -> &'static str {
    match kind {
        TerminalKind::User => "user",
        TerminalKind::Process => "process",
        TerminalKind::Agent => "agent",
    }
}

fn command_label(json: &str) -> String {
    match serde_json::from_str::<Option<Vec<String>>>(json) {
        Ok(Some(command)) => command.join(" "),
        _ => "login shell".to_owned(),
    }
}

/// Milliseconds since the Unix epoch.
pub fn unix_millis() -> u64 {
    u64::try_from(now_millis()).unwrap_or(0)
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use swarm_term::{Palette, Rgb, Size};

    fn request(command: Option<Vec<String>>) -> CreateTerminal {
        CreateTerminal {
            kind: TerminalKind::Agent,
            command,
            cwd: None,
            size: Size {
                cols: 80,
                rows: 24,
                cell_width: 8,
                cell_height: 16,
            },
            palette: Palette {
                fg: Rgb(0, 0, 0),
                bg: Rgb(0, 0, 0),
                cursor: Rgb(0, 0, 0),
                ansi: [Rgb(0, 0, 0); 16],
            },
            task: Some("task-1".to_owned()),
        }
    }

    fn new_task(project: ProjectId, ports: &[u16]) -> NewTask<'_> {
        NewTask {
            project,
            name: "Fix it",
            branch: "swarm/fix-it",
            base: "main",
            pr_base: "develop",
            worktree: Path::new("/repo/.worktrees/fix-it"),
            ports,
            branch_source: BranchSource::Derived,
        }
    }

    #[test]
    fn migrations_set_the_schema_version() {
        let store = Store::open_in_memory().expect("store");

        let version: i64 = store
            .connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .expect("version");

        assert_eq!(usize::try_from(version).expect("version"), MIGRATIONS.len());
    }

    #[test]
    fn migrations_run_once_on_a_second_open() {
        let store = Store::open_in_memory().expect("store");

        let store = Store::migrated(store.connection).expect("second open");

        assert_eq!(store.leftovers().expect("leftovers"), Vec::new());
    }

    #[test]
    fn a_database_from_the_first_schema_keeps_its_data() {
        let connection = Connection::open_in_memory().expect("connection");
        connection.execute_batch(MIGRATIONS[0]).expect("old schema");
        connection
            .pragma_update(None, "user_version", 1)
            .expect("version");
        connection
            .execute(
                "INSERT INTO terminals (kind, task, command, status, created_at)
                 VALUES ('agent', 'task-1', 'null', 'running', 5)",
                [],
            )
            .expect("old row");

        let store = Store::migrated(connection).expect("migrated");

        let leftovers = store.leftovers().expect("leftovers");
        assert_eq!(leftovers.len(), 1);
        assert_eq!(leftovers[0].id, TerminalId(1));
        assert_eq!(store.list_projects().expect("projects"), Vec::new());
    }

    #[test]
    fn a_database_from_the_second_schema_keeps_its_tasks() {
        let connection = Connection::open_in_memory().expect("connection");
        connection.execute_batch(MIGRATIONS[0]).expect("schema 1");
        connection.execute_batch(MIGRATIONS[1]).expect("schema 2");
        connection
            .pragma_update(None, "user_version", 2)
            .expect("version");
        connection
            .execute(
                "INSERT INTO projects (path, name, added_at) VALUES ('/repo', 'repo', 1)",
                [],
            )
            .expect("project");
        connection
            .execute(
                "INSERT INTO tasks (project, name, branch, base, worktree, ports, created_at)
                 VALUES (1, 'old', 'swarm/old', 'main', '/repo/.worktrees/old', '5170', 1)",
                [],
            )
            .expect("task");

        let store = Store::migrated(connection).expect("migrated");

        let tasks = store.list_tasks(ProjectId(1)).expect("tasks");
        assert_eq!(tasks[0].name, "old");
        assert_eq!(tasks[0].setup_exit, None);
    }

    #[test]
    fn ids_come_from_the_row_id() {
        let store = Store::open_in_memory().expect("store");

        let first = store.insert_starting(&request(None)).expect("first");
        let second = store.insert_starting(&request(None)).expect("second");

        assert_eq!((first, second), (TerminalId(1), TerminalId(2)));
    }

    #[test]
    fn a_new_row_is_starting() {
        let store = Store::open_in_memory().expect("store");

        let id = store.insert_starting(&request(None)).expect("insert");

        assert_eq!(store.status(id).expect("status"), Status::Starting);
    }

    #[test]
    fn running_keeps_the_pid_and_start_time() {
        let store = Store::open_in_memory().expect("store");
        let id = store.insert_starting(&request(None)).expect("insert");

        store.mark_running(id, Some(42), Some(7)).expect("running");

        let leftovers = store.leftovers().expect("leftovers");
        assert_eq!(leftovers[0].pid, Some(42));
        assert_eq!(leftovers[0].started_us, Some(7));
    }

    #[test]
    fn exited_and_stopped_rows_are_not_leftovers() {
        let store = Store::open_in_memory().expect("store");
        let exited = store.insert_starting(&request(None)).expect("insert");
        let stopped = store.insert_starting(&request(None)).expect("insert");
        let running = store.insert_starting(&request(None)).expect("insert");

        store
            .mark_exited(exited, Some(&ExitStatus::Code(0)))
            .expect("exited");
        store.mark_stopped(stopped).expect("stopped");

        let ids: Vec<_> = store
            .leftovers()
            .expect("leftovers")
            .into_iter()
            .map(|leftover| leftover.id)
            .collect();
        assert_eq!(ids, [running]);
        assert_eq!(store.status(exited).expect("status"), Status::Exited);
        assert_eq!(store.status(stopped).expect("status"), Status::Stopped);
    }

    #[test]
    fn the_command_is_shown_as_a_label() {
        let store = Store::open_in_memory().expect("store");
        store
            .insert_starting(&request(Some(vec!["/bin/sh".into(), "-c".into()])))
            .expect("insert");

        let leftovers = store.leftovers().expect("leftovers");

        assert_eq!(leftovers[0].command, "/bin/sh -c");
    }

    #[test]
    fn adding_a_project_twice_returns_the_first() {
        let store = Store::open_in_memory().expect("store");

        let first = store
            .add_project(Path::new("/repo"), "repo")
            .expect("first");
        let second = store
            .add_project(Path::new("/repo"), "other")
            .expect("second");

        assert_eq!(first, second);
        assert_eq!(store.list_projects().expect("list").len(), 1);
    }

    #[test]
    fn a_task_keeps_its_ports_and_setup_terminal() {
        let store = Store::open_in_memory().expect("store");
        let project = store
            .add_project(Path::new("/repo"), "repo")
            .expect("project");

        let task = store
            .add_task(&new_task(project.id, &[5170, 5171]))
            .expect("task");
        store
            .set_setup_terminal(task.id, Some(TerminalId(9)))
            .expect("setup terminal");

        let tasks = store.list_tasks(project.id).expect("tasks");
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].ports, [5170, 5171]);
        assert_eq!(tasks[0].setup_terminal, Some(TerminalId(9)));
    }

    #[test]
    fn finishing_the_setup_keeps_the_exit_and_clears_the_terminal() {
        let store = Store::open_in_memory().expect("store");
        let project = store
            .add_project(Path::new("/repo"), "repo")
            .expect("project");
        let task = store.add_task(&new_task(project.id, &[])).expect("task");
        store
            .set_setup_terminal(task.id, Some(TerminalId(9)))
            .expect("setup terminal");

        store
            .finish_setup(task.id, Some(&ExitStatus::Code(3)))
            .expect("finish");

        let tasks = store.list_tasks(project.id).expect("tasks");
        assert_eq!(tasks[0].setup_terminal, None);
        assert_eq!(tasks[0].setup_exit, Some(ExitStatus::Code(3)));
    }

    #[test]
    fn ports_are_listed_across_projects() {
        let store = Store::open_in_memory().expect("store");
        let first = store.add_project(Path::new("/a"), "a").expect("project");
        let second = store.add_project(Path::new("/b"), "b").expect("project");
        store
            .add_task(&new_task(first.id, &[5170, 5171]))
            .expect("task");
        store.add_task(&new_task(second.id, &[5172])).expect("task");

        let mut ports = store.all_task_ports().expect("ports");
        ports.sort_unstable();

        assert_eq!(ports, [5170, 5171, 5172]);
    }

    #[test]
    fn clearing_removes_every_setup_terminal() {
        let store = Store::open_in_memory().expect("store");
        let project = store
            .add_project(Path::new("/repo"), "repo")
            .expect("project");
        let task = store.add_task(&new_task(project.id, &[])).expect("task");
        store
            .set_setup_terminal(task.id, Some(TerminalId(9)))
            .expect("setup terminal");

        store.clear_setup_terminals().expect("clear");

        let tasks = store.list_tasks(project.id).expect("tasks");
        assert_eq!(tasks[0].setup_terminal, None);
        assert!(tasks[0].ports.is_empty());
    }

    fn new_agent(task: TaskId) -> NewAgent<'static> {
        NewAgent {
            story_writer: false,
            project: ProjectId(1),
            task: Some(task),
            role: AgentRole::Orchestrator,
            kind: AgentKind::ClaudeCode,
            model: "opus",
            session_id: Some("session-1"),
            name: "orchestrator",
            worktree: Path::new("/repo/.worktrees/fix-it"),
            branch: "swarm/fix-it",
            ports: &[],
        }
    }

    #[test]
    fn a_story_writer_is_stored_as_one_and_other_agents_are_not() {
        let (store, task) = store_with_task();
        let writer = store
            .add_agent(&NewAgent {
                story_writer: true,
                name: "story",
                ..new_agent(task)
            })
            .expect("writer");
        let other = store.add_agent(&new_agent(task)).expect("other");

        let writer = store.agent(writer.id).expect("read").expect("writer");
        let other = store.agent(other.id).expect("read").expect("other");

        assert!(writer.story_writer);
        assert!(!other.story_writer);
    }

    fn store_with_task() -> (Store, TaskId) {
        let store = Store::open_in_memory().expect("store");
        let project = store
            .add_project(Path::new("/repo"), "repo")
            .expect("project");
        let task = store.add_task(&new_task(project.id, &[])).expect("task");

        (store, task.id)
    }

    #[test]
    fn a_new_agent_starts_unknown_and_starting() {
        let (store, task) = store_with_task();

        let agent = store.add_agent(&new_agent(task)).expect("agent");

        assert_eq!(agent.status, AgentStatus::Unknown);
        assert_eq!(agent.lifecycle, AgentLifecycle::Starting);
        assert_eq!(agent.terminal, None);
    }

    #[test]
    fn tasks_list_their_agents() {
        let (store, task) = store_with_task();
        let agent = store.add_agent(&new_agent(task)).expect("agent");

        let tasks = store.list_tasks(ProjectId(1)).expect("tasks");

        assert_eq!(tasks[0].agents, [agent]);
    }

    #[test]
    fn a_saved_agent_keeps_status_message_terminal_and_lifecycle() {
        let (store, task) = store_with_task();
        let mut agent = store.add_agent(&new_agent(task)).expect("agent");
        agent.terminal = Some(TerminalId(4));
        agent.status = AgentStatus::Blocked(swarm_term::BlockedKind::Question);
        agent.message = Some("Red or blue?".to_owned());
        agent.lifecycle = AgentLifecycle::Running;

        store.save_agent(&agent).expect("save");

        assert_eq!(
            store.agent(agent.id).expect("agent").expect("row").info,
            agent
        );
    }

    #[test]
    fn the_session_id_is_stored_apart_from_the_info() {
        let (store, task) = store_with_task();
        let agent = store.add_agent(&new_agent(task)).expect("agent");

        store
            .set_agent_session(agent.id, "session-2")
            .expect("session");

        let stored = store.agent(agent.id).expect("agent").expect("row");
        assert_eq!(stored.session_id.as_deref(), Some("session-2"));
    }

    fn running_agent(store: &Store, new: &NewAgent<'_>) -> AgentInfo {
        let mut agent = store.add_agent(new).expect("agent");
        agent.lifecycle = AgentLifecycle::Running;
        agent.terminal = Some(TerminalId(2));
        agent.status = AgentStatus::Working;
        agent.message = Some("Writing".to_owned());
        store.save_agent(&agent).expect("save");

        agent
    }

    #[test]
    fn recovery_makes_running_agents_resumable_when_their_session_is_confirmed() {
        let (store, task) = store_with_task();
        let agent = running_agent(&store, &new_agent(task));
        store.confirm_agent_session(agent.id).expect("confirm");

        store.recover_agents().expect("recover");

        let recovered = store.agent(agent.id).expect("agent").expect("row").info;
        assert_eq!(recovered.lifecycle, AgentLifecycle::Resumable);
        assert_eq!(recovered.status, AgentStatus::Unknown);
        assert_eq!(recovered.message, None);
        assert_eq!(recovered.terminal, None);
    }

    #[test]
    fn recovery_stops_agents_with_an_unconfirmed_session() {
        let (store, task) = store_with_task();
        let agent = running_agent(&store, &new_agent(task));

        store.recover_agents().expect("recover");

        let recovered = store.agent(agent.id).expect("agent").expect("row").info;
        assert_eq!(recovered.lifecycle, AgentLifecycle::Stopped);
    }

    #[test]
    fn recovery_stops_agents_without_a_session() {
        let (store, task) = store_with_task();
        let mut new = new_agent(task);
        new.session_id = None;
        let agent = store.add_agent(&new).expect("agent");

        store.recover_agents().expect("recover");

        let recovered = store.agent(agent.id).expect("agent").expect("row").info;
        assert_eq!(recovered.lifecycle, AgentLifecycle::Stopped);
    }

    #[test]
    fn the_revision_is_stored_and_recovery_raises_it() {
        let (store, task) = store_with_task();
        let mut agent = running_agent(&store, &new_agent(task));
        assert_eq!(agent.revision, 0);
        agent.revision = 3;
        store.save_agent(&agent).expect("save");

        store.recover_agents().expect("recover");

        let recovered = store.agent(agent.id).expect("agent").expect("row").info;
        assert_eq!(recovered.revision, 4);
        assert_eq!(store.list_agents(task).expect("list")[0].revision, 4);
    }

    #[test]
    fn recovery_leaves_finished_agents_alone() {
        let (store, task) = store_with_task();
        let mut agent = store.add_agent(&new_agent(task)).expect("agent");
        agent.lifecycle = AgentLifecycle::Resumable;
        agent.status = AgentStatus::Done;
        store.save_agent(&agent).expect("save");

        store.recover_agents().expect("recover");

        assert_eq!(
            store.agent(agent.id).expect("agent").expect("row").info,
            agent
        );
    }

    #[test]
    fn the_hangup_migration_clears_errors_of_ended_agents_stopped_with_129() {
        let hangup = MIGRATIONS
            .iter()
            .position(|migration| migration.contains("Exited with code 129"))
            .expect("migration");
        let connection = Connection::open_in_memory().expect("connection");
        for migration in &MIGRATIONS[..hangup] {
            connection.execute_batch(migration).expect("old schema");
        }
        connection
            .pragma_update(None, "user_version", i64::try_from(hangup).expect("count"))
            .expect("version");
        connection
            .execute(
                "INSERT INTO projects (path, name, added_at) VALUES ('/repo', 'repo', 1)",
                [],
            )
            .expect("project");
        connection
            .execute(
                "INSERT INTO tasks (project, name, branch, base, worktree, ports, created_at)
                 VALUES (1, 'old', 'swarm/old', 'main', '/repo/.worktrees/old', '', 1)",
                [],
            )
            .expect("task");
        for (lifecycle, message) in [
            ("Resumable", "Exited with code 129"),
            ("Resumable", "Exited with code 1"),
            ("Running", "Exited with code 129"),
        ] {
            connection
                .execute(
                    "INSERT INTO agents (project, task, role, kind, model, status, message,
                         lifecycle, created_at, name, worktree, branch)
                     VALUES (1, 1, '\"Orchestrator\"', '\"ClaudeCode\"', 'model',
                         '\"Error\"', ?1, ?2, 1, 'agent', '/repo/.worktrees/old', 'swarm/old')",
                    params![message, format!("\"{lifecycle}\"")],
                )
                .expect("agent");
        }

        let store = Store::migrated(connection).expect("migrate");
        let info = |id| {
            store
                .agent(AgentId(id))
                .expect("query")
                .expect("agent")
                .info
        };

        assert_eq!(info(1).status, AgentStatus::Unknown);
        assert_eq!(info(1).message, None);
        assert_eq!(info(2).status, AgentStatus::Error);
        assert_eq!(info(3).status, AgentStatus::Error);
    }

    #[test]
    fn a_database_from_the_third_schema_gets_the_agents_table() {
        let connection = Connection::open_in_memory().expect("connection");
        for migration in &MIGRATIONS[..3] {
            connection.execute_batch(migration).expect("old schema");
        }
        connection
            .pragma_update(None, "user_version", 3)
            .expect("version");
        connection
            .execute(
                "INSERT INTO projects (path, name, added_at) VALUES ('/repo', 'repo', 1)",
                [],
            )
            .expect("project");
        connection
            .execute(
                "INSERT INTO tasks (project, name, branch, base, worktree, ports, created_at)
                 VALUES (1, 'old', 'swarm/old', 'main', '/repo/.worktrees/old', '', 1)",
                [],
            )
            .expect("task");

        let store = Store::migrated(connection).expect("migrated");

        let tasks = store.list_tasks(ProjectId(1)).expect("tasks");
        assert_eq!(tasks[0].name, "old");
        assert_eq!(tasks[0].agents, Vec::new());
    }
    #[test]
    fn a_database_from_the_current_schema_keeps_its_rows() {
        let connection = Connection::open_in_memory().expect("connection");
        for migration in &MIGRATIONS[..4] {
            connection.execute_batch(migration).expect("old schema");
        }
        connection
            .pragma_update(None, "user_version", 4)
            .expect("version");
        connection
            .execute(
                "INSERT INTO projects (path, name, added_at) VALUES ('/repo', 'repo', 1)",
                [],
            )
            .expect("project");
        connection
            .execute(
                "INSERT INTO tasks (project, name, branch, base, worktree, ports, created_at)
                 VALUES (1, 'old', 'swarm/old', 'main', '/repo/.worktrees/old', '5170', 1)",
                [],
            )
            .expect("task");
        connection
            .execute(
                "INSERT INTO agents (task, role, kind, model, session_id, terminal, status,
                     message, lifecycle, revision, session_confirmed, created_at)
                 VALUES (1, '\"Orchestrator\"', '\"ClaudeCode\"', 'opus', 'abc', NULL,
                     '\"Idle\"', 'hi', '\"Resumable\"', 7, 1, 2)",
                [],
            )
            .expect("agent");

        let store = Store::migrated(connection).expect("migrated");

        let tasks = store.list_tasks(ProjectId(1)).expect("tasks");
        assert_eq!(tasks[0].name, "old");
        assert_eq!(tasks[0].ports, [5170]);
        assert!(!tasks[0].briefed);
        assert_eq!(tasks[0].created_by, None);
        let agent = &tasks[0].agents[0];
        assert_eq!(agent.id, AgentId(1));
        assert_eq!(agent.project, ProjectId(1));
        assert_eq!(agent.task, Some(TaskId(1)));
        assert_eq!(agent.name, "orchestrator");
        assert_eq!(agent.worktree, Path::new("/repo/.worktrees/old"));
        assert_eq!(agent.branch, "swarm/old");
        assert_eq!(agent.revision, 7);
        assert_eq!(agent.message.as_deref(), Some("hi"));
        let stored = store.agent(AgentId(1)).expect("agent").expect("row");
        assert_eq!(stored.session_id.as_deref(), Some("abc"));
        assert!(stored.session_confirmed);
        assert_eq!(store.all_task_ports().expect("ports"), [5170]);
    }

    #[test]
    fn a_new_task_has_no_pull_request_and_does_not_close_after_merge() {
        let (store, task) = store_with_task();

        let info = store.task(task).expect("task").expect("open");

        assert_eq!(info.pull_request, None);
        assert!(!info.close_after_merge);
        assert_eq!(info.pr_base, "develop");
    }

    #[test]
    fn the_pull_request_and_the_after_merge_choice_are_kept() {
        let (store, task) = store_with_task();
        let link = PrLink {
            number: 42,
            url: "https://github.com/acme/widgets/pull/42".to_owned(),
            head: "a".repeat(40),
        };

        store.set_pull_request(task, &link, true).expect("save");
        let info = store.task(task).expect("task").expect("open");
        assert_eq!(info.pull_request, Some(link));
        assert!(info.close_after_merge);

        store
            .set_pull_request_head(task, &"b".repeat(40))
            .expect("head");
        let info = store.task(task).expect("task").expect("open");
        assert_eq!(info.pull_request.expect("link").head, "b".repeat(40));

        store.set_close_after_merge(task, false).expect("flag");
        let info = store.task(task).expect("task").expect("open");
        assert!(info.pull_request.is_some());
        assert!(!info.close_after_merge);
    }

    #[test]
    fn a_pull_request_head_needs_a_pull_request() {
        let (store, task) = store_with_task();

        store
            .set_pull_request_head(task, &"b".repeat(40))
            .expect("head");

        let info = store.task(task).expect("task").expect("open");
        assert_eq!(info.pull_request, None);
    }

    /// The migration that adds `pr_number` is the fourteenth.
    const PULL_REQUEST_MIGRATION: usize = 13;

    #[test]
    fn a_database_from_before_pull_requests_keeps_its_tasks() {
        let connection = Connection::open_in_memory().expect("connection");
        let before = PULL_REQUEST_MIGRATION;
        for migration in &MIGRATIONS[..before] {
            connection.execute_batch(migration).expect("old schema");
        }
        connection
            .pragma_update(None, "user_version", i64::try_from(before).expect("count"))
            .expect("version");
        connection
            .execute(
                "INSERT INTO projects (path, name, added_at) VALUES ('/repo', 'repo', 1)",
                [],
            )
            .expect("project");
        connection
            .execute(
                "INSERT INTO tasks (project, name, branch, base, worktree, ports, created_at)
                 VALUES (1, 'old', 'swarm/old', 'main', '/repo/.worktrees/old', '', 1)",
                [],
            )
            .expect("task");

        let store = Store::migrated(connection).expect("migrated");

        let tasks = store.list_tasks(ProjectId(1)).expect("tasks");
        assert_eq!(tasks[0].name, "old");
        assert_eq!(tasks[0].pull_request, None);
        assert!(!tasks[0].close_after_merge);
        assert_eq!(tasks[0].pr_base, "", "unset until the project fills it in");
    }

    #[test]
    fn a_pull_request_from_before_the_pushed_commit_was_kept_has_an_empty_head() {
        let connection = Connection::open_in_memory().expect("connection");
        let before = PULL_REQUEST_MIGRATION + 1;
        for migration in &MIGRATIONS[..before] {
            connection.execute_batch(migration).expect("old schema");
        }
        connection
            .pragma_update(None, "user_version", i64::try_from(before).expect("count"))
            .expect("version");
        connection
            .execute(
                "INSERT INTO projects (path, name, added_at) VALUES ('/repo', 'repo', 1)",
                [],
            )
            .expect("project");
        connection
            .execute(
                "INSERT INTO tasks (project, name, branch, base, worktree, ports, created_at,
                     pr_number, pr_url)
                 VALUES (1, 'old', 'swarm/old', 'main', '/repo/.worktrees/old', '', 1,
                     7, 'https://github.com/acme/widgets/pull/7')",
                [],
            )
            .expect("task");

        let store = Store::migrated(connection).expect("migrated");

        let task = &store.list_tasks(ProjectId(1)).expect("tasks")[0];
        let link = task.pull_request.as_ref().expect("link");
        assert_eq!(link.number, 7);
        assert_eq!(link.head, "");
    }

    #[test]
    fn an_agent_without_a_task_is_kept() {
        let (store, _) = store_with_task();
        let mut new = new_agent(TaskId(1));
        new.task = None;
        new.role = AgentRole::StartOrchestrator;
        new.name = "start";

        let agent = store.add_agent(&new).expect("agent");

        let stored = store.agent(agent.id).expect("agent").expect("row").info;
        assert_eq!(stored.task, None);
        assert_eq!(stored.name, "start");
    }

    #[test]
    fn worker_ports_count_as_used() {
        let (store, task) = store_with_task();
        let mut new = new_agent(task);
        new.ports = &[5180, 5181];
        store.add_agent(&new).expect("agent");

        assert_eq!(store.all_task_ports().expect("ports"), [5180, 5181]);
    }

    #[test]
    fn the_ports_of_a_stopped_worker_are_free_again() {
        let (store, task) = store_with_task();
        let mut new = new_agent(task);
        new.ports = &[5180, 5181];
        let mut worker = store.add_agent(&new).expect("agent");

        worker.lifecycle = AgentLifecycle::Stopped;
        store.save_agent(&worker).expect("save");

        assert!(store.all_task_ports().expect("ports").is_empty());

        worker.lifecycle = AgentLifecycle::Resumable;
        store.save_agent(&worker).expect("save");

        assert_eq!(store.all_task_ports().expect("ports"), [5180, 5181]);
    }

    #[test]
    fn a_database_from_the_sixth_schema_keeps_its_terminals() {
        let connection = Connection::open_in_memory().expect("connection");
        for migration in &MIGRATIONS[..6] {
            connection.execute_batch(migration).expect("old schema");
        }
        connection
            .pragma_update(None, "user_version", 6)
            .expect("version");
        connection
            .execute(
                "INSERT INTO terminals (kind, task, command, status, created_at)
                 VALUES ('process', 'task:1', '[\"sleep\",\"1\"]', 'exited', 5)",
                [],
            )
            .expect("old row");

        let store = Store::migrated(connection).expect("migrated");

        assert_eq!(store.status(TerminalId(1)).expect("status"), Status::Exited);
        assert_eq!(store.process(TerminalId(1)).expect("process"), None);
    }

    #[test]
    fn a_process_terminal_keeps_its_owner_and_name() {
        let store = Store::open_in_memory().expect("store");
        let id = store.insert_starting(&request(None)).expect("terminal");
        let meta = ProcessMeta {
            owner: AgentId(4),
            name: Some("dev server".to_owned()),
        };

        store.set_process(id, &meta).expect("set");

        assert_eq!(store.process(id).expect("get"), Some(meta));
    }

    #[test]
    fn the_start_agent_is_the_one_that_starts_or_runs() {
        let (store, task) = store_with_task();
        let project = ProjectId(1);
        assert_eq!(store.start_agent(project).expect("none"), None);

        let mut new = new_agent(task);
        new.task = None;
        new.role = AgentRole::StartOrchestrator;
        new.name = "start";
        let mut first = store.add_agent(&new).expect("agent");
        assert_eq!(
            store
                .start_agent(project)
                .expect("starting")
                .map(|agent| agent.id),
            Some(first.id)
        );

        first.lifecycle = AgentLifecycle::Stopped;
        store.save_agent(&first).expect("save");
        assert_eq!(store.start_agent(project).expect("stopped"), None);

        let second = store.add_agent(&new).expect("second");
        assert_eq!(
            store
                .start_agent(project)
                .expect("running")
                .map(|agent| agent.id),
            Some(second.id)
        );
        assert_eq!(
            store.start_agent(ProjectId(2)).expect("other project"),
            None
        );
    }

    #[test]
    fn a_project_agent_is_found_by_its_role() {
        let (store, task) = store_with_task();
        let project = ProjectId(1);
        let mut new = new_agent(task);
        new.task = None;
        new.role = AgentRole::Grill;
        new.name = "grill";

        let grill = store.add_agent(&new).expect("grill");

        assert_eq!(
            store
                .project_agent(project, AgentRole::Grill)
                .expect("grill")
                .map(|agent| agent.id),
            Some(grill.id)
        );
        assert_eq!(store.start_agent(project).expect("start"), None);
    }

    #[test]
    fn a_deleted_agent_takes_its_messages_along() {
        let (store, task) = store_with_task();
        let worker = store.add_agent(&new_agent(task)).expect("agent");
        store
            .add_message(&message(None, worker.id, "brief"))
            .expect("message");

        store.delete_agent(worker.id).expect("delete");

        assert!(store.agent(worker.id).expect("read").is_none());
        assert!(!store.has_unread(worker.id).expect("unread"));
    }

    #[test]
    fn a_deleted_task_is_gone() {
        let (store, task) = store_with_task();

        store.delete_task(task).expect("delete");

        assert!(store.task(task).expect("read").is_none());
    }

    #[test]
    fn a_task_can_be_recorded_with_its_creator() {
        let (store, _) = store_with_task();

        let task = store
            .add_task_by(&new_task(ProjectId(1), &[]), Some(AgentId(9)))
            .expect("task");

        assert_eq!(task.created_by, Some(AgentId(9)));
        assert_eq!(
            store.task(task.id).expect("read").expect("task").created_by,
            Some(AgentId(9))
        );
    }

    #[test]
    fn a_task_remembers_who_created_it() {
        let (store, task) = store_with_task();

        store.set_task_created_by(task, AgentId(9)).expect("set");

        let stored = store.task(task).expect("task").expect("row");
        assert_eq!(stored.created_by, Some(AgentId(9)));
    }

    #[test]
    fn an_agent_has_its_own_ports() {
        let (store, task) = store_with_task();
        let mut new = new_agent(task);
        new.ports = &[5180, 5181];
        let agent = store.add_agent(&new).expect("agent");

        assert_eq!(store.agent_ports(agent.id).expect("ports"), [5180, 5181]);
        assert_eq!(
            store.agent_ports(AgentId(99)).expect("none"),
            Vec::<u16>::new()
        );
    }

    #[test]
    fn confirming_a_task_marks_it_briefed() {
        let (store, task) = store_with_task();
        assert!(!store.task(task).expect("task").expect("row").briefed);

        store.confirm_task(task).expect("confirm");

        assert!(store.task(task).expect("task").expect("row").briefed);
    }

    fn message(from: Option<AgentId>, to: AgentId, text: &str) -> NewMessage<'_> {
        NewMessage {
            project: ProjectId(1),
            task: Some(TaskId(1)),
            from,
            to,
            kind: MessageKind::Report,
            text,
            delivered: false,
        }
    }

    #[test]
    fn unread_messages_are_taken_once_in_order() {
        let (store, task) = store_with_task();
        let sender = store.add_agent(&new_agent(task)).expect("sender");
        let mut worker = new_agent(task);
        worker.name = "api";
        worker.role = AgentRole::Worker;
        let worker = store.add_agent(&worker).expect("worker");
        store
            .add_message(&message(Some(worker.id), sender.id, "first"))
            .expect("first");
        store
            .add_message(&message(None, sender.id, "second"))
            .expect("second");
        store
            .add_message(&message(None, worker.id, "other"))
            .expect("other");
        assert!(store.has_unread(sender.id).expect("unread"));

        let (taken, delivery) = store.take_unread(sender.id).expect("take");

        assert_eq!(taken.len(), 2);
        assert_eq!(delivery.ids.len(), 2);
        assert_eq!(taken[0].text, "first");
        assert_eq!(taken[0].from_name, "api");
        assert_eq!(taken[0].from, Some(worker.id));
        assert_eq!(taken[1].from_name, "swarm");
        assert_eq!(taken[1].from, None);
        assert!(store.take_unread(sender.id).expect("again").0.is_empty());
        assert!(!store.has_unread(sender.id).expect("unread"));
        assert_eq!(store.take_unread(worker.id).expect("other").0.len(), 1);
    }

    #[test]
    fn reading_does_not_mark_until_told() {
        let (store, task) = store_with_task();
        let agent = store.add_agent(&new_agent(task)).expect("agent");
        store
            .add_message(&message(None, agent.id, "one"))
            .expect("message");

        let first = store.unread(agent.id).expect("unread");
        let again = store.unread(agent.id).expect("unread");
        store.mark_delivered(&[first[0].id]).expect("mark");

        assert_eq!(first, again);
        assert!(store.unread(agent.id).expect("unread").is_empty());
    }

    #[test]
    fn a_message_delivered_on_arrival_is_not_unread() {
        let (store, task) = store_with_task();
        let agent = store.add_agent(&new_agent(task)).expect("agent");
        let mut brief = message(None, agent.id, "brief");
        brief.delivered = true;

        store.add_message(&brief).expect("brief");

        assert!(store.take_unread(agent.id).expect("take").0.is_empty());
    }

    /// The migration that adds `ended_at` is the ninth.
    const END_MIGRATION: usize = 8;

    #[test]
    fn the_end_migration_turns_agent_seconds_into_milliseconds() {
        let connection = Connection::open_in_memory().expect("memory");
        for migration in &MIGRATIONS[..END_MIGRATION] {
            connection.execute_batch(migration).expect("schema");
        }
        connection
            .execute(
                "INSERT INTO projects (path, name, added_at) VALUES ('/p', 'p', 1)",
                [],
            )
            .expect("project");
        connection
            .execute(
                "INSERT INTO tasks (project, name, branch, base, worktree, ports, created_at)
                 VALUES (1, 't', 'b', 'main', '/w', '', 1)",
                [],
            )
            .expect("task");
        connection
            .execute(
                "INSERT INTO agents (project, role, kind, model, status, lifecycle, created_at,
                     name, worktree, branch, task)
                 VALUES (1, '\"Worker\"', '\"ClaudeCode\"', 'm', '\"Unknown\"', '\"Stopped\"',
                     1700000000, 'w', '/w', 'b', 1)",
                [],
            )
            .expect("agent");
        connection
            .pragma_update(
                None,
                "user_version",
                i64::try_from(END_MIGRATION).expect("count"),
            )
            .expect("version");

        let store = Store::migrated(connection).expect("migrate");
        let agent = store.agent(AgentId(1)).expect("query").expect("agent");

        assert_eq!(agent.info.created_at, 1_700_000_000_000);
        assert_eq!(agent.info.ended_at, None);
        assert_eq!(store.base_commit(AgentId(1)).expect("base"), None);
    }

    #[test]
    fn a_new_agent_has_a_creation_time_in_milliseconds() {
        let (store, task) = store_with_task();
        let before = unix_millis();

        let agent = store.add_agent(&new_agent(task)).expect("agent");
        let stored = store.agent(agent.id).expect("query").expect("agent");

        assert!(agent.created_at >= before);
        assert_eq!(stored.info.created_at, agent.created_at);
        assert_eq!(stored.info.ended_at, None);
    }

    #[test]
    fn the_start_time_is_saved() {
        let (store, task) = store_with_task();
        let mut agent = store.add_agent(&new_agent(task)).expect("agent");
        assert_eq!(agent.started_at, None);

        agent.started_at = Some(4321);
        store.save_agent(&agent).expect("save");
        let stored = store.agent(agent.id).expect("query").expect("agent");

        assert_eq!(stored.info.started_at, Some(4321));
    }

    #[test]
    fn the_end_time_is_saved_and_cleared() {
        let (store, task) = store_with_task();
        let mut agent = store.add_agent(&new_agent(task)).expect("agent");

        agent.lifecycle = AgentLifecycle::Resumable;
        agent.ended_at = Some(1234);
        store.save_agent(&agent).expect("save");
        let ended = store.agent(agent.id).expect("query").expect("agent");

        agent.lifecycle = AgentLifecycle::Running;
        agent.ended_at = None;
        store.save_agent(&agent).expect("save");
        let again = store.agent(agent.id).expect("query").expect("agent");

        assert_eq!(ended.info.ended_at, Some(1234));
        assert_eq!(again.info.ended_at, None);
    }

    #[test]
    fn recovery_sets_the_end_time() {
        let (store, task) = store_with_task();
        let agent = running_agent(&store, &new_agent(task));

        store.recover_agents().expect("recover");
        let stored = store.agent(agent.id).expect("query").expect("agent");

        assert!(stored.info.ended_at.is_some());
    }

    #[test]
    fn the_base_commit_is_kept() {
        let (store, task) = store_with_task();
        let agent = store.add_agent(&new_agent(task)).expect("agent");

        store.set_base_commit(agent.id, "abc123").expect("set");

        assert_eq!(
            store.base_commit(agent.id).expect("base").as_deref(),
            Some("abc123")
        );
    }

    #[test]
    fn delivery_time_is_read_back_and_shared_by_a_batch() {
        let (store, task) = store_with_task();
        let agent = store.add_agent(&new_agent(task)).expect("agent");
        let first = store
            .add_message(&message(None, agent.id, "one"))
            .expect("one");
        let second = store
            .add_message(&message(None, agent.id, "two"))
            .expect("two");
        assert_eq!(first.delivered_at, None);

        let delivery = store.mark_delivered(&[first.id, second.id]).expect("mark");
        let again = store.mark_delivered(&[first.id]).expect("again");
        let listed = store
            .list_messages(first.project, first.task, 10)
            .expect("list");

        assert_eq!(delivery.ids, vec![first.id, second.id]);
        assert!(again.ids.is_empty());
        assert_eq!(listed[0].delivered_at, Some(delivery.delivered_at));
        assert_eq!(listed[1].delivered_at, Some(delivery.delivered_at));
    }

    fn new_comment(task: TaskId) -> NewComment {
        NewComment {
            task,
            parent: None,
            source: swarm_protocol::ReviewSource::Live,
            anchor: CommentAnchor::Line(LineAnchor {
                worktree: PathBuf::from("/repo/.worktrees/fix-it"),
                path: PathBuf::from("api.txt"),
                side: DiffSide::New,
                line: 1,
                text: "one".to_owned(),
                before: None,
                after: None,
            }),
            body: "Cache it.".to_owned(),
        }
    }

    #[test]
    fn a_comment_takes_the_delivery_time_of_the_message_that_carried_it() {
        let (store, task) = store_with_task();
        let agent = store.add_agent(&new_agent(task)).expect("agent");
        let pending = store
            .add_comment(&new_comment(task), CommentState::Pending)
            .expect("pending");
        let sent = store
            .add_comment(&new_comment(task), CommentState::Pending)
            .expect("sent");
        let message = store
            .add_message(&message(None, agent.id, "2 comments"))
            .expect("message");

        let waiting = store
            .mark_comment_sent(sent.id, None, message.id)
            .expect("mark");
        assert_eq!(waiting.delivered_at, None);
        assert_eq!(
            store.comments_in_messages(&[message.id]).expect("carried"),
            [waiting]
        );

        let delivery = store.mark_delivered(&[message.id]).expect("deliver");

        let carried = store.comments_in_messages(&[message.id]).expect("carried");
        assert_eq!(carried.len(), 1);
        assert_eq!(carried[0].delivered_at, Some(delivery.delivered_at));
        assert_eq!(
            store.comment(sent.id).expect("read").expect("row"),
            carried[0]
        );
        assert_eq!(store.task_comments(task).expect("list")[1], carried[0]);
        assert_eq!(
            store
                .comment(pending.id)
                .expect("read")
                .expect("row")
                .delivered_at,
            None
        );
    }

    /// The migration that adds `comments.message` is the sixteenth.
    const COMMENT_MESSAGE_MIGRATION: usize = 15;

    #[test]
    fn a_database_from_before_comment_messages_links_sent_comments_to_their_message() {
        let connection = Connection::open_in_memory().expect("connection");
        let before = COMMENT_MESSAGE_MIGRATION;
        for migration in &MIGRATIONS[..before] {
            connection.execute_batch(migration).expect("old schema");
        }
        connection
            .pragma_update(None, "user_version", i64::try_from(before).expect("count"))
            .expect("version");
        connection
            .execute_batch(
                "INSERT INTO projects (path, name, added_at) VALUES ('/repo', 'repo', 1);
                 INSERT INTO tasks (project, name, branch, base, worktree, ports, created_at)
                     VALUES (1, 'old', 'swarm/old', 'main', '/repo/.worktrees/old', '', 1);
                 INSERT INTO messages (project, task, to_agent, kind, text, sent_at, delivered_at)
                     VALUES (1, 1, 1, '\"Report\"', 'noise', 9, 9);
                 INSERT INTO messages (project, task, to_agent, kind, text, sent_at, delivered_at)
                     VALUES (1, 1, 1, '\"Comment\"', 'c', 10, 20);
                 INSERT INTO comments (task, source, worktree, path, side, line, anchor_text,
                         body, state, created_at, sent_at)
                     VALUES (1, '\"Live\"', x'2f', x'61', '\"New\"', 1, 'one', 'A',
                         '\"Sent\"', 5, 11),
                         (1, '\"Merged\"', x'2f', x'61', '\"New\"', 1, 'one', 'B',
                         '\"Pending\"', 6, NULL)",
            )
            .expect("old rows");

        let store = Store::migrated(connection).expect("migrated");

        let comments = store.task_comments(TaskId(1)).expect("comments");
        assert_eq!(comments[0].delivered_at, Some(20));
        assert_eq!(comments[1].delivered_at, None);
    }

    #[test]
    fn a_message_delivered_on_arrival_carries_its_delivery_time() {
        let (store, task) = store_with_task();
        let agent = store.add_agent(&new_agent(task)).expect("agent");
        let mut brief = message(None, agent.id, "brief");
        brief.delivered = true;

        let info = store.add_message(&brief).expect("brief");

        assert_eq!(info.delivered_at, Some(info.sent_at));
    }

    #[test]
    fn listed_messages_are_the_newest_ones_oldest_first() {
        let (store, task) = store_with_task();
        let agent = store.add_agent(&new_agent(task)).expect("agent");
        for number in 0..5 {
            store
                .add_message(&message(None, agent.id, &format!("m{number}")))
                .expect("message");
        }

        let listed = store
            .list_messages(agent.project, Some(task), 3)
            .expect("list");
        let texts: Vec<&str> = listed.iter().map(|message| message.text.as_str()).collect();

        assert_eq!(texts, ["m2", "m3", "m4"]);
    }

    #[test]
    fn messages_without_a_task_belong_to_the_start_orchestrator() {
        let (store, task) = store_with_task();
        let agent = store.add_agent(&new_agent(task)).expect("agent");
        let project = agent.project;
        let mut start = message(None, agent.id, "for start");
        start.task = None;
        store.add_message(&start).expect("start");
        store
            .add_message(&message(None, agent.id, "for task"))
            .expect("task");

        let start_messages = store.list_messages(project, None, 10).expect("start");
        let task_messages = store.list_messages(project, Some(task), 10).expect("task");
        let other = store
            .list_messages(ProjectId(project.0 + 1), None, 10)
            .expect("other");

        assert_eq!(start_messages.len(), 1);
        assert_eq!(start_messages[0].text, "for start");
        assert_eq!(task_messages.len(), 1);
        assert_eq!(task_messages[0].text, "for task");
        assert!(other.is_empty());
    }

    #[test]
    fn a_failed_transaction_leaves_no_row_behind() {
        let (store, task) = store_with_task();
        let agent = store.add_agent(&new_agent(task)).expect("agent");

        let failed: Result<(), Error> = store.atomically(|store| {
            store.add_message(&message(None, agent.id, "lost"))?;

            Err(Error::Invalid("second step failed".to_owned()))
        });
        assert!(failed.is_err());
        assert!(
            store
                .list_messages(agent.project, Some(task), 10)
                .expect("list")
                .is_empty()
        );

        store
            .atomically(|store| store.add_message(&message(None, agent.id, "kept")))
            .expect("commit");
        let kept = store
            .list_messages(agent.project, Some(task), 10)
            .expect("list");
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].text, "kept");
    }

    #[test]
    fn no_creature_is_caught_in_a_new_database() {
        let store = Store::open_in_memory().expect("store");

        assert!(store.catches().expect("catches").is_empty());
    }

    #[test]
    fn the_first_catch_counts_one_and_each_next_catch_one_more() {
        let store = Store::open_in_memory().expect("store");

        let first = store.record_catch("apis-mellifera").expect("first catch");
        let second = store.record_catch("apis-mellifera").expect("second catch");

        assert_eq!((first.count, second.count), (1, 2));
        assert_eq!(first.first_caught_at, second.first_caught_at);
    }

    #[test]
    fn each_creature_has_its_own_catch() {
        let store = Store::open_in_memory().expect("store");

        store.record_catch("vespa-crabro").expect("hornet");
        store.record_catch("apis-mellifera").expect("bee");
        store.record_catch("vespa-crabro").expect("hornet again");

        let counts: Vec<(String, u32)> = store
            .catches()
            .expect("catches")
            .into_iter()
            .map(|catch| (catch.creature, catch.count))
            .collect();

        assert_eq!(counts.len(), 2);
        assert!(counts.contains(&("vespa-crabro".to_owned(), 2)));
        assert!(counts.contains(&("apis-mellifera".to_owned(), 1)));
    }

    const DAY: u64 = 24 * 60 * 60 * 1000;

    #[test]
    fn visits_are_kept_and_listed_the_first_first() {
        let store = Store::open_in_memory().expect("store");

        store.record_visit(3_000).expect("third");
        store.record_visit(1_000).expect("first");

        assert_eq!(store.visits_since(0).expect("visits"), [1_000, 3_000]);
    }

    #[test]
    fn visits_before_the_time_asked_for_are_left_out() {
        let store = Store::open_in_memory().expect("store");
        store.record_visit(1_000).expect("old");
        store.record_visit(5_000).expect("new");

        assert_eq!(store.visits_since(2_000).expect("visits"), [5_000]);
    }

    #[test]
    fn a_visit_forgets_the_visits_more_than_a_day_older() {
        let store = Store::open_in_memory().expect("store");
        store.record_visit(1_000).expect("old");

        store.record_visit(1_000 + DAY + 1).expect("new");

        assert_eq!(store.visits_since(0).expect("visits"), [1_000 + DAY + 1]);
    }

    /// The migration that adds the `merges` table is the seventeenth.
    const MERGES_MIGRATION: usize = 16;

    #[test]
    fn a_database_from_before_merges_keeps_its_tasks_and_counts_none() {
        assert!(MIGRATIONS[MERGES_MIGRATION].contains("CREATE TABLE merges"));
        let connection = Connection::open_in_memory().expect("connection");
        for migration in &MIGRATIONS[..MERGES_MIGRATION] {
            connection.execute_batch(migration).expect("old schema");
        }
        connection
            .pragma_update(
                None,
                "user_version",
                i64::try_from(MERGES_MIGRATION).expect("count"),
            )
            .expect("version");
        connection
            .execute_batch(
                "INSERT INTO projects (path, name, added_at) VALUES ('/repo', 'repo', 1);
                 INSERT INTO tasks (project, name, branch, base, worktree, ports, created_at)
                     VALUES (1, 'old', 'swarm/old', 'main', '/repo/.worktrees/old', '', 1)",
            )
            .expect("old rows");

        let store = Store::migrated(connection).expect("migrated");

        assert_eq!(store.merge_count().expect("count"), 0);
        assert_eq!(store.hundredth_merge_at().expect("hundredth"), None);
        assert_eq!(store.open_task_count().expect("open"), 1);
        assert!(store.record_merge(TaskId(1)).expect("record"));
        assert_eq!(store.merge_count().expect("count"), 1);
    }

    #[test]
    fn a_new_database_has_no_merges() {
        let store = Store::open_in_memory().expect("store");

        assert_eq!(store.merge_count().expect("count"), 0);
        assert_eq!(store.hundredth_merge_at().expect("hundredth"), None);
    }

    #[test]
    fn merges_are_counted_once_per_task() {
        let store = Store::open_in_memory().expect("store");

        assert!(store.record_merge(TaskId(7)).expect("first"));
        assert!(!store.record_merge(TaskId(7)).expect("repeat"));
        assert!(store.record_merge(TaskId(8)).expect("other"));

        assert_eq!(store.merge_count().expect("count"), 2);
    }

    /// The migration that adds `merge_requested_pr` is the eighteenth.
    const MERGE_REQUEST_MIGRATION: usize = 17;

    #[test]
    fn a_database_from_before_merge_requests_has_none() {
        assert!(MIGRATIONS[MERGE_REQUEST_MIGRATION].contains("merge_requested_pr"));
        let connection = Connection::open_in_memory().expect("connection");
        for migration in &MIGRATIONS[..MERGE_REQUEST_MIGRATION] {
            connection.execute_batch(migration).expect("old schema");
        }
        connection
            .pragma_update(
                None,
                "user_version",
                i64::try_from(MERGE_REQUEST_MIGRATION).expect("count"),
            )
            .expect("version");
        connection
            .execute_batch(
                "INSERT INTO projects (path, name, added_at) VALUES ('/repo', 'repo', 1);
                 INSERT INTO tasks (project, name, branch, base, worktree, ports, created_at)
                     VALUES (1, 'old', 'swarm/old', 'main', '/repo/.worktrees/old', '', 1)",
            )
            .expect("old rows");

        let store = Store::migrated(connection).expect("migrated");

        assert!(!store.merge_requested(TaskId(1), 1).expect("requested"));
        store.request_merge(TaskId(1), 1).expect("request");
        assert!(store.merge_requested(TaskId(1), 1).expect("requested"));
    }

    #[test]
    fn a_merge_request_belongs_to_one_pull_request_of_one_task() {
        let (store, task) = store_with_task();
        let project = store.list_projects().expect("projects")[0].id;
        let other = store.add_task(&new_task(project, &[])).expect("other").id;
        assert!(!store.merge_requested(task, 42).expect("before"));

        store.request_merge(task, 42).expect("request");

        assert!(store.merge_requested(task, 42).expect("same"));
        assert!(
            !store
                .merge_requested(task, 43)
                .expect("another pull request")
        );
        assert!(!store.merge_requested(other, 42).expect("another task"));
    }

    #[test]
    fn a_merge_request_for_a_new_pull_request_replaces_the_old_one() {
        let (store, task) = store_with_task();
        store.request_merge(task, 42).expect("first");

        store.request_merge(task, 43).expect("second");

        assert!(!store.merge_requested(task, 42).expect("old"));
        assert!(store.merge_requested(task, 43).expect("new"));
    }

    #[test]
    fn the_hundredth_merge_keeps_the_time_of_the_hundredth_row() {
        let store = Store::open_in_memory().expect("store");
        for task in 1..=99 {
            store.record_merge(TaskId(task)).expect("record");
        }
        assert_eq!(store.merge_count().expect("count"), 99);
        assert_eq!(store.hundredth_merge_at().expect("hundredth"), None);

        store.record_merge(TaskId(100)).expect("hundredth");
        store.record_merge(TaskId(101)).expect("after");
        store
            .connection
            .execute("UPDATE merges SET merged_at = id * 1000", [])
            .expect("times");

        assert_eq!(store.merge_count().expect("count"), 101);
        assert_eq!(
            store.hundredth_merge_at().expect("hundredth"),
            Some(100_000)
        );
    }

    #[test]
    fn only_open_tasks_count() {
        let (store, first) = store_with_task();
        let project = store.list_projects().expect("projects")[0].id;
        let second = store.add_task(&new_task(project, &[])).expect("second").id;
        assert_eq!(store.open_task_count().expect("open"), 2);

        store.close_task(first).expect("close");

        assert_eq!(store.open_task_count().expect("open"), 1);
        store.close_task(second).expect("close");
        assert_eq!(store.open_task_count().expect("open"), 0);
    }

    fn rows(store: &Store, table: &str) -> i64 {
        store
            .connection
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .expect("count")
    }

    /// A closed task with an agent, a message, a comment with a reply and a merge.
    fn project_with_a_closed_task() -> (Store, StoredProject, TaskId) {
        let (store, task) = store_with_task();
        let project = store.list_projects().expect("projects").remove(0);
        let agent = store.add_agent(&new_agent(task)).expect("agent");
        store
            .add_message(&message(None, agent.id, "brief"))
            .expect("message");
        let comment = store
            .add_comment(&new_comment(task), CommentState::Pending)
            .expect("comment");
        let reply = NewComment {
            parent: Some(comment.id),
            ..new_comment(task)
        };
        store
            .add_comment(&reply, CommentState::Pending)
            .expect("reply");
        store.record_merge(task).expect("merge");
        store.close_task(task).expect("close");

        (store, project, task)
    }

    #[test]
    fn a_project_with_open_tasks_cannot_be_removed_and_the_message_names_them() {
        let (store, first) = store_with_task();
        let project = store.list_projects().expect("projects")[0].id;
        let second = NewTask {
            name: "Menu bar usage",
            ..new_task(project, &[])
        };
        store.add_task(&second).expect("second");

        let refused = store.remove_project(project).expect_err("refused");

        assert_eq!(
            refused.to_string(),
            "close its 2 tasks first: Fix it, Menu bar usage"
        );
        store.close_task(first).expect("close");
        let refused = store.remove_project(project).expect_err("still one");
        assert_eq!(
            refused.to_string(),
            "close its 1 task first: Menu bar usage"
        );
        assert_eq!(store.list_projects().expect("projects").len(), 1);
        assert_eq!(rows(&store, "tasks"), 2);
    }

    #[test]
    fn an_unknown_project_cannot_be_removed() {
        let (store, _) = store_with_task();

        let refused = store.remove_project(ProjectId(42)).expect_err("refused");

        assert!(matches!(refused, Error::UnknownProject(42)), "{refused}");
        assert_eq!(store.list_projects().expect("projects").len(), 1);
    }

    #[test]
    fn removing_a_project_deletes_its_closed_tasks_with_every_row_that_belongs_to_them() {
        let (store, project, task) = project_with_a_closed_task();
        let other = store
            .add_project(Path::new("/other"), "other")
            .expect("other project");
        let kept = store.add_task(&new_task(other.id, &[])).expect("kept task");
        let kept_agent = store
            .add_agent(&NewAgent {
                project: other.id,
                ..new_agent(kept.id)
            })
            .expect("kept agent");
        store
            .add_message(&NewMessage {
                project: other.id,
                task: Some(kept.id),
                ..message(None, kept_agent.id, "kept brief")
            })
            .expect("kept message");
        store
            .add_comment(&new_comment(kept.id), CommentState::Pending)
            .expect("kept comment");
        store.record_merge(kept.id).expect("kept merge");

        store.remove_project(project.id).expect("removed");

        assert_eq!(store.project(project.id).expect("read"), None);
        assert_eq!(store.task_including_closed(task).expect("read"), None);
        assert_eq!(rows(&store, "comments"), 1, "the other project keeps it");
        assert_eq!(rows(&store, "merges"), 2, "both merges still count");
        assert_eq!(rows(&store, "messages"), 1, "the other project keeps it");
        assert_eq!(
            rows(&store, "agents"),
            1,
            "the other project keeps its agent"
        );
        assert_eq!(rows(&store, "tasks"), 1);
        assert_eq!(store.list_tasks(other.id).expect("tasks").len(), 1);
        assert_eq!(
            store
                .list_messages(other.id, Some(kept.id), 10)
                .expect("messages")
                .len(),
            1
        );
        assert_eq!(store.list_projects().expect("projects"), [other]);
    }

    #[test]
    fn the_start_orchestrator_and_its_messages_go_with_the_project() {
        let (store, task) = store_with_task();
        let project = store.list_projects().expect("projects")[0].id;
        store.close_task(task).expect("close");
        let mut start = new_agent(task);
        start.task = None;
        start.role = AgentRole::StartOrchestrator;
        let start = store.add_agent(&start).expect("start");
        let note = NewMessage {
            task: None,
            ..message(None, start.id, "hello")
        };
        store.add_message(&note).expect("message");

        store.remove_project(project).expect("removed");

        assert_eq!(rows(&store, "agents"), 0);
        assert_eq!(rows(&store, "messages"), 0);
    }

    fn a_mark(task_path: &str) -> ReviewMark {
        ReviewMark {
            worktree: PathBuf::from("/w"),
            path: PathBuf::from(task_path),
            viewed: Some(1),
            folded: None,
        }
    }

    #[test]
    fn removing_a_project_removes_the_review_marks_of_its_tasks() {
        let (mut store, project, task) = project_with_a_closed_task();
        store
            .set_review_marks(task, &[a_mark("a.rs")])
            .expect("marks");

        store.remove_project(project.id).expect("removed");

        assert_eq!(rows(&store, "review_marks"), 0);
    }

    #[test]
    fn a_story_is_kept_and_read_back() {
        let (store, task) = store_with_task();
        let agent = store.add_agent(&new_agent(task)).expect("agent");

        store
            .set_story(&a_story(task, agent.id, "abc", u64::MAX, "{}"))
            .expect("story");
        let stored = store.story(task).expect("read").expect("story");

        assert_eq!(
            (
                stored.commit.as_str(),
                stored.fingerprint,
                stored.json.as_str()
            ),
            ("abc", u64::MAX, "{}")
        );
        assert_eq!(stored.agent, Some(agent.id));
    }

    #[test]
    fn a_task_without_a_story_has_none() {
        let (store, task) = store_with_task();

        assert_eq!(store.story(task).expect("read"), None);
    }

    #[test]
    fn a_new_story_replaces_the_old_one() {
        let (store, task) = store_with_task();
        let agent = store.add_agent(&new_agent(task)).expect("agent");
        store
            .set_story(&a_story(task, agent.id, "one", 1, "{}"))
            .expect("first");

        store
            .set_story(&a_story(task, agent.id, "two", 2, "[]"))
            .expect("second");

        assert_eq!(rows(&store, "stories"), 1);
        assert_eq!(
            store.story(task).expect("read").expect("story").commit,
            "two"
        );
    }

    #[test]
    fn deleting_a_task_removes_its_story() {
        let (store, task) = store_with_task();
        store
            .set_story(&a_story(task, AgentId(1), "one", 1, "{}"))
            .expect("story");

        store.delete_task(task).expect("deleted");

        assert_eq!(rows(&store, "stories"), 0);
    }

    #[test]
    fn closing_a_task_removes_its_story() {
        let (store, task) = store_with_task();
        let agent = store.add_agent(&new_agent(task)).expect("agent");
        store
            .set_story(&a_story(task, agent.id, "one", 1, "{}"))
            .expect("story");

        store.close_task(task).expect("close");

        assert_eq!(rows(&store, "stories"), 0);
    }

    #[test]
    fn removing_a_project_removes_the_stories_of_its_tasks() {
        let (store, project, task) = project_with_a_closed_task();
        store
            .set_story(&a_story(task, AgentId(1), "one", 1, "{}"))
            .expect("story");

        store.remove_project(project.id).expect("removed");

        assert_eq!(rows(&store, "stories"), 0);
    }

    fn a_step_mark(step: &str, digest: u64) -> StoryMark {
        StoryMark {
            step: step.to_owned(),
            digest,
        }
    }

    #[test]
    fn a_story_mark_is_kept_with_its_digest() {
        let (store, task) = store_with_task();

        store
            .set_story_mark(task, "s2", u64::MAX, true)
            .expect("mark");
        store.set_story_mark(task, "s1", 7, true).expect("mark");

        assert_eq!(
            store.story_marks(task).expect("marks"),
            vec![a_step_mark("s1", 7), a_step_mark("s2", u64::MAX)]
        );
    }

    #[test]
    fn a_story_mark_is_cleared() {
        let (store, task) = store_with_task();
        store.set_story_mark(task, "s1", 7, true).expect("mark");

        store.set_story_mark(task, "s1", 7, false).expect("clear");

        assert_eq!(store.story_marks(task).expect("marks"), Vec::new());
    }

    #[test]
    fn a_story_mark_is_replaced_by_a_new_digest() {
        let (store, task) = store_with_task();
        store.set_story_mark(task, "s1", 7, true).expect("mark");

        store.set_story_mark(task, "s1", 8, true).expect("again");

        assert_eq!(
            store.story_marks(task).expect("marks"),
            vec![a_step_mark("s1", 8)]
        );
    }

    #[test]
    fn deleting_a_task_removes_its_story_marks() {
        let (store, task) = store_with_task();
        store.set_story_mark(task, "s1", 7, true).expect("mark");

        store.delete_task(task).expect("deleted");

        assert_eq!(rows(&store, "story_marks"), 0);
    }

    #[test]
    fn closing_a_task_removes_its_story_marks() {
        let (store, task) = store_with_task();
        store.set_story_mark(task, "s1", 7, true).expect("mark");

        store.close_task(task).expect("close");

        assert_eq!(rows(&store, "story_marks"), 0);
    }

    #[test]
    fn removing_a_project_removes_the_story_marks_of_its_tasks() {
        let (store, project, task) = project_with_a_closed_task();
        store.set_story_mark(task, "s1", 7, true).expect("mark");

        store.remove_project(project.id).expect("removed");

        assert_eq!(rows(&store, "story_marks"), 0);
    }

    fn a_story(
        task: TaskId,
        agent: AgentId,
        commit: &'static str,
        fingerprint: u64,
        json: &'static str,
    ) -> NewStory<'static> {
        NewStory {
            task,
            commit,
            fingerprint,
            json,
            agent,
        }
    }

    fn a_step_comment(task: TaskId, step: Option<&str>, finding: Option<&str>) -> NewComment {
        NewComment {
            anchor: CommentAnchor::Step(swarm_protocol::StepAnchor {
                step: step.map(str::to_owned),
                title: "Look up the cell".to_owned(),
                code: vec![swarm_protocol::story::CodeRef {
                    path: "src/grid.rs".to_owned(),
                    lines: Some([40, 53]),
                }],
                finding: finding.map(str::to_owned),
            }),
            ..new_comment(task)
        }
    }

    #[test]
    fn a_step_comment_round_trips() {
        let (store, task) = store_with_task();

        for (step, finding) in [
            (Some("s1"), Some("f1")),
            (Some("s1"), None),
            (None, Some("f2")),
            (None, None),
        ] {
            let new = a_step_comment(task, step, finding);

            let saved = store.add_comment(&new, CommentState::Pending).expect("add");

            assert_eq!(saved.anchor, new.anchor);
            assert_eq!(store.comment(saved.id).expect("read"), Some(saved));
        }
    }

    #[test]
    fn a_database_from_before_step_comments_keeps_its_line_comments() {
        let connection = Connection::open_in_memory().expect("connection");
        let before = MIGRATIONS.len() - 2;
        for migration in &MIGRATIONS[..before] {
            connection.execute_batch(migration).expect("old schema");
        }
        connection
            .pragma_update(None, "user_version", i64::try_from(before).expect("count"))
            .expect("version");
        connection
            .execute(
                "INSERT INTO projects (path, name, added_at) VALUES ('/repo', 'repo', 1)",
                [],
            )
            .expect("project");
        connection
            .execute(
                "INSERT INTO tasks (project, name, branch, base, worktree, ports, created_at)
                 VALUES (1, 'old', 'swarm/old', 'main', '/repo/.worktrees/old', '', 1)",
                [],
            )
            .expect("task");
        connection
            .execute(
                "INSERT INTO comments (task, source, worktree, path, side, line, anchor_text,
                     body, state, created_at)
                 VALUES (1, '\"Live\"', CAST('/w' AS BLOB), CAST('a.rs' AS BLOB), '\"New\"', 3, 'x', 'Old.', '\"Pending\"', 1)",
                [],
            )
            .expect("comment");

        let store = Store::migrated(connection).expect("migrated");

        let comments = store.task_comments(TaskId(1)).expect("comments");
        let line = comments[0].anchor.line().expect("a line anchor");
        assert_eq!((line.line, line.text.as_str()), (3, "x"));
    }

    #[test]
    fn dismissed_findings_are_kept_sorted_and_cleared() {
        let (store, task) = store_with_task();

        store.set_finding_dismissed(task, "b", true).expect("b");
        store.set_finding_dismissed(task, "a", true).expect("a");
        store.set_finding_dismissed(task, "a", true).expect("again");
        assert_eq!(
            store.dismissed_findings(task).expect("dismissed"),
            vec!["a".to_owned(), "b".to_owned()]
        );

        store
            .set_finding_dismissed(task, "a", false)
            .expect("clear");
        assert_eq!(
            store.dismissed_findings(task).expect("dismissed"),
            vec!["b".to_owned()]
        );
    }

    #[test]
    fn deleting_closing_or_removing_a_project_clears_dismissals() {
        let (store, task) = store_with_task();
        store.set_finding_dismissed(task, "a", true).expect("a");
        store.close_task(task).expect("close");
        assert_eq!(rows(&store, "story_dismissals"), 0);

        let (store, task) = store_with_task();
        store.set_finding_dismissed(task, "a", true).expect("a");
        store.delete_task(task).expect("delete");
        assert_eq!(rows(&store, "story_dismissals"), 0);

        let (store, project, task) = project_with_a_closed_task();
        store.set_finding_dismissed(task, "a", true).expect("a");
        store.remove_project(project.id).expect("removed");
        assert_eq!(rows(&store, "story_dismissals"), 0);
    }

    #[test]
    fn closing_a_task_removes_its_review_marks() {
        let (mut store, task) = store_with_task();
        store
            .set_review_marks(task, &[a_mark("a.rs")])
            .expect("marks");

        store.close_task(task).expect("close");

        assert_eq!(rows(&store, "review_marks"), 0);
    }

    #[test]
    fn the_same_path_added_again_is_a_new_empty_project() {
        let (store, project, _) = project_with_a_closed_task();
        store.remove_project(project.id).expect("removed");

        let again = store
            .add_project(&project.path, &project.name)
            .expect("added again");

        assert_eq!(
            store.list_projects().expect("projects"),
            std::slice::from_ref(&again)
        );
        assert!(store.list_tasks(again.id).expect("tasks").is_empty());
        assert_eq!(store.start_agent(again.id).expect("start"), None);
        assert_eq!(rows(&store, "agents"), 0);
    }

    #[test]
    fn a_merge_stays_counted_and_a_later_task_gets_a_new_id_and_counts_too() {
        let (store, project, task) = project_with_a_closed_task();
        store.remove_project(project.id).expect("removed");
        assert_eq!(store.merge_count().expect("count"), 1);

        let again = store
            .add_project(&project.path, &project.name)
            .expect("added again");
        let later = store.add_task(&new_task(again.id, &[])).expect("task");
        assert!(later.id > task, "the deleted id is not used again");

        assert!(store.record_merge(later.id).expect("record"));
        assert_eq!(store.merge_count().expect("count"), 2);
    }

    #[test]
    fn a_removal_that_fails_half_way_deletes_nothing() {
        let (store, project, _) = project_with_a_closed_task();
        store
            .connection
            .execute_batch(
                "CREATE TRIGGER refuse_project_delete BEFORE DELETE ON projects
                 BEGIN SELECT RAISE(ABORT, 'no'); END",
            )
            .expect("trigger");

        store.remove_project(project.id).expect_err("failed");

        assert_eq!(rows(&store, "projects"), 1);
        assert_eq!(rows(&store, "tasks"), 1);
        assert_eq!(rows(&store, "agents"), 1);
        assert_eq!(rows(&store, "messages"), 1);
        assert_eq!(rows(&store, "comments"), 2);
        assert_eq!(rows(&store, "merges"), 1);
    }

    /// The migration that makes row ids only grow is the nineteenth.
    const GROWING_IDS_MIGRATION: usize = 18;

    const GROWING_IDS_TABLES: [&str; 5] = ["projects", "tasks", "agents", "messages", "comments"];

    type Column = (String, String, bool, Option<String>, i64);

    fn columns_of(connection: &Connection, table: &str) -> Vec<Column> {
        let mut statement = connection
            .prepare(&format!(
                "SELECT name, type, \"notnull\", dflt_value, pk
                 FROM pragma_table_info('{table}') ORDER BY cid"
            ))
            .expect("prepare");

        statement
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })
            .expect("columns")
            .collect::<rusqlite::Result<_>>()
            .expect("rows")
    }

    fn values_of(connection: &Connection, table: &str) -> Vec<Vec<rusqlite::types::Value>> {
        let mut statement = connection
            .prepare(&format!("SELECT * FROM {table} ORDER BY id"))
            .expect("prepare");
        let width = statement.column_count();

        statement
            .query_map([], |row| (0..width).map(|index| row.get(index)).collect())
            .expect("values")
            .collect::<rusqlite::Result<_>>()
            .expect("rows")
    }

    fn top_id(connection: &Connection, table: &str) -> i64 {
        connection
            .query_row(&format!("SELECT MAX(id) FROM {table}"), [], |row| {
                row.get(0)
            })
            .expect("top id")
    }

    /// Rows with gaps in their ids, in every table the migration rebuilds.
    fn database_before_growing_ids() -> Connection {
        let connection = Connection::open_in_memory().expect("connection");
        for migration in &MIGRATIONS[..GROWING_IDS_MIGRATION] {
            connection.execute_batch(migration).expect("old schema");
        }
        connection
            .pragma_update(
                None,
                "user_version",
                i64::try_from(GROWING_IDS_MIGRATION).expect("count"),
            )
            .expect("version");
        connection
            .execute_batch(
                "INSERT INTO projects (id, path, name, added_at)
                     VALUES (1, '/one', 'one', 10), (3, '/three', 'three', 30);
                 INSERT INTO tasks (id, project, name, branch, base, worktree, ports,
                     setup_terminal, created_at, setup_exit, briefed, created_by, approved,
                     closed_at, closing_at, pr_number, pr_url, close_after_merge, pr_head,
                     pr_base, merge_requested_pr)
                     VALUES
                     (2, 1, 'old', 'swarm/old', 'main', '/one/.worktrees/old', '5170,5171',
                      7, 20, 'exit', 1, 4, -5, 25, 24, 12, 'https://example.test/12', 1,
                      'abc123', 'develop', 12),
                     (6, 3, 'newer', 'swarm/newer', 'main', '/three/.worktrees/newer', '',
                      NULL, 60, NULL, 0, NULL, NULL, NULL, NULL, NULL, NULL, 0, NULL, NULL,
                      NULL);
                 INSERT INTO agents (id, project, task, role, kind, model, session_id,
                     terminal, status, message, lifecycle, revision, session_confirmed,
                     created_at, name, worktree, branch, ports, ended_at, base_commit,
                     started_at)
                     VALUES
                     (4, 1, 2, 'orchestrator', 'claude', 'opus', 'session', 8, 'idle', 'hi',
                      'running', 3, 1, 21000, 'orchestrator', '/one/.worktrees/old',
                      'swarm/old', '5170', 22000, 'def456', 21500),
                     (9, 3, NULL, 'start', 'claude', 'opus', NULL, NULL, 'unknown', NULL,
                      'starting', 0, 0, 61000, 'start', '/three', 'main', '', NULL, NULL,
                      NULL);
                 INSERT INTO messages (id, project, task, from_agent, to_agent, kind, text,
                     sent_at, delivered_at)
                     VALUES
                     (5, 1, 2, NULL, 4, 'report', 'done', 23000, 23500),
                     (8, 3, NULL, 9, 9, 'report', 'unread', 62000, NULL);
                 INSERT INTO comments (id, task, parent, source, worktree, path, side, line,
                     anchor_text, before_text, after_text, body, state, to_agent, outdated,
                     created_at, sent_at, message)
                     VALUES
                     (3, 2, NULL, 'live', x'2f6f6e65', x'6170692e747874', 'new', 4, 'one',
                      NULL, 'two', 'Cache it.', 'sent', 4, 0, 24000, 24500, 5),
                     (11, 2, 3, 'live', x'2f6f6e65', x'6170692e747874', 'new', 4, 'one',
                      'zero', NULL, 'Done.', 'pending', NULL, 1, 25000, NULL, NULL)",
            )
            .expect("old rows");

        connection
    }

    #[test]
    fn a_database_from_before_growing_ids_keeps_every_row_column_and_index() {
        let connection = database_before_growing_ids();
        let columns: Vec<_> = GROWING_IDS_TABLES
            .iter()
            .map(|table| columns_of(&connection, table))
            .collect();
        let values: Vec<_> = GROWING_IDS_TABLES
            .iter()
            .map(|table| values_of(&connection, table))
            .collect();

        // Only this migration: later ones add columns.
        connection
            .execute_batch(MIGRATIONS[GROWING_IDS_MIGRATION])
            .expect("migrated");
        let store = Store { connection };

        for (index, table) in GROWING_IDS_TABLES.iter().enumerate() {
            assert_eq!(
                columns_of(&store.connection, table),
                columns[index],
                "the columns of {table}"
            );
            assert_eq!(
                values_of(&store.connection, table),
                values[index],
                "the rows of {table}"
            );
            let sql: String = store
                .connection
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
                    params![table],
                    |row| row.get(0),
                )
                .expect("table sql");
            assert!(sql.contains("AUTOINCREMENT"), "{table}: {sql}");
        }

        let names = |kind: &str| -> Vec<String> {
            let mut statement = store
                .connection
                .prepare("SELECT name FROM sqlite_master WHERE type = ?1 ORDER BY name")
                .expect("prepare");

            statement
                .query_map(params![kind], |row| row.get(0))
                .expect("names")
                .collect::<rusqlite::Result<_>>()
                .expect("rows")
        };
        assert!(
            names("table")
                .iter()
                .all(|name| !name.ends_with("_rebuilt")),
            "{:?}",
            names("table")
        );
        assert_eq!(
            names("index")
                .into_iter()
                .filter(|name| !name.starts_with("sqlite_"))
                .collect::<Vec<_>>(),
            ["comments_task", "messages_unread"]
        );

        let parents = |table: &str| -> Vec<String> {
            let mut statement = store
                .connection
                .prepare(&format!(
                    "SELECT \"table\" FROM pragma_foreign_key_list('{table}') ORDER BY \"table\""
                ))
                .expect("prepare");

            statement
                .query_map([], |row| row.get(0))
                .expect("parents")
                .collect::<rusqlite::Result<_>>()
                .expect("rows")
        };
        assert_eq!(parents("tasks"), ["projects"]);
        assert_eq!(parents("agents"), ["projects", "tasks"]);
        assert_eq!(parents("messages"), ["projects", "tasks"]);
        assert_eq!(parents("comments"), ["comments", "tasks"]);
        let broken: i64 = store
            .connection
            .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
                row.get(0)
            })
            .expect("check");
        assert_eq!(broken, 0);
    }

    #[test]
    fn after_the_migration_an_id_above_every_old_row_is_used_even_when_the_top_row_goes() {
        let connection = database_before_growing_ids();
        let tops: Vec<i64> = GROWING_IDS_TABLES
            .iter()
            .map(|table| top_id(&connection, table))
            .collect();
        assert_eq!(tops, [3, 6, 9, 8, 11]);
        let store = Store::migrated(connection).expect("migrated");

        store
            .connection
            .execute_batch(
                "DELETE FROM comments WHERE id = 11;
                 DELETE FROM messages WHERE id = 8;
                 DELETE FROM agents WHERE id = 9;
                 DELETE FROM tasks WHERE id = 6;
                 DELETE FROM projects WHERE id = 3",
            )
            .expect("delete the top rows");

        let project = store
            .add_project(Path::new("/four"), "four")
            .expect("project");
        let task = store.add_task(&new_task(project.id, &[])).expect("task");
        let agent = store
            .add_agent(&NewAgent {
                project: project.id,
                ..new_agent(task.id)
            })
            .expect("agent");
        let sent = store
            .add_message(&NewMessage {
                project: project.id,
                task: Some(task.id),
                ..message(None, agent.id, "new")
            })
            .expect("message");
        let comment = store
            .add_comment(&new_comment(task.id), CommentState::Pending)
            .expect("comment");

        assert_eq!(
            [project.id.0, task.id.0, agent.id.0, sent.id.0, comment.id.0],
            [4, 7, 10, 9, 12]
        );
    }

    #[test]
    fn a_removed_project_leaves_its_ids_unused_in_every_table() {
        let (store, project, task) = project_with_a_closed_task();
        let tops: Vec<i64> = GROWING_IDS_TABLES
            .iter()
            .map(|table| top_id(&store.connection, table))
            .collect();

        store.remove_project(project.id).expect("removed");
        let again = store
            .add_project(&project.path, &project.name)
            .expect("added again");
        let later = store.add_task(&new_task(again.id, &[])).expect("task");
        let agent = store
            .add_agent(&NewAgent {
                project: again.id,
                ..new_agent(later.id)
            })
            .expect("agent");
        let sent = store
            .add_message(&NewMessage {
                project: again.id,
                task: Some(later.id),
                ..message(None, agent.id, "again")
            })
            .expect("message");
        let comment = store
            .add_comment(&new_comment(later.id), CommentState::Pending)
            .expect("comment");

        assert_eq!(task.0, tops[1].unsigned_abs());
        let ids = [again.id.0, later.id.0, agent.id.0, sent.id.0, comment.id.0];
        for ((table, top), id) in GROWING_IDS_TABLES.iter().zip(tops).zip(ids) {
            assert!(id > top.unsigned_abs(), "{table}: {id} is not above {top}");
        }
    }

    /// The migration that adds the plan draft column is the twentieth.
    const PLAN_DRAFT_MIGRATION: usize = 19;

    fn store_with_project() -> (Store, StoredProject) {
        let store = Store::open_in_memory().expect("store");
        let project = store
            .add_project(Path::new("/repo"), "repo")
            .expect("project");

        (store, project)
    }

    #[test]
    fn a_new_project_has_no_plan_draft() {
        let (store, project) = store_with_project();

        assert_eq!(store.plan_draft(project.id).expect("draft"), None);
    }

    #[test]
    fn a_saved_plan_draft_reads_back() {
        let (store, project) = store_with_project();

        store
            .set_plan_draft(project.id, Some("## What\n\nlogin"))
            .expect("saved");

        assert_eq!(
            store.plan_draft(project.id).expect("draft").as_deref(),
            Some("## What\n\nlogin")
        );
    }

    #[test]
    fn saving_a_plan_draft_again_replaces_it() {
        let (store, project) = store_with_project();
        store
            .set_plan_draft(project.id, Some("first"))
            .expect("first");

        store
            .set_plan_draft(project.id, Some("second"))
            .expect("second");

        assert_eq!(
            store.plan_draft(project.id).expect("draft").as_deref(),
            Some("second")
        );
    }

    #[test]
    fn saving_no_text_clears_the_plan_draft() {
        let (store, project) = store_with_project();
        store
            .set_plan_draft(project.id, Some("draft"))
            .expect("saved");

        store.set_plan_draft(project.id, None).expect("cleared");

        assert_eq!(store.plan_draft(project.id).expect("draft"), None);
    }

    #[test]
    fn a_plan_draft_belongs_to_its_project() {
        let (store, project) = store_with_project();
        let other = store
            .add_project(Path::new("/other"), "other")
            .expect("other project");

        store
            .set_plan_draft(project.id, Some("draft"))
            .expect("saved");

        assert_eq!(store.plan_draft(other.id).expect("draft"), None);
    }

    #[test]
    fn adding_the_same_project_again_keeps_its_plan_draft() {
        let (store, project) = store_with_project();
        store
            .set_plan_draft(project.id, Some("draft"))
            .expect("saved");

        let again = store
            .add_project(&project.path, "renamed")
            .expect("added again");

        assert_eq!(again.id, project.id);
        assert_eq!(
            store.plan_draft(project.id).expect("draft").as_deref(),
            Some("draft")
        );
    }

    #[test]
    fn a_plan_draft_of_an_unknown_project_is_an_error() {
        let (store, _) = store_with_project();

        let read = store.plan_draft(ProjectId(42)).expect_err("read");
        let written = store
            .set_plan_draft(ProjectId(42), Some("draft"))
            .expect_err("written");

        assert!(matches!(read, Error::UnknownProject(42)), "{read}");
        assert!(matches!(written, Error::UnknownProject(42)), "{written}");
    }

    #[test]
    fn a_removed_project_takes_its_plan_draft_along() {
        let (store, project) = store_with_project();
        store
            .set_plan_draft(project.id, Some("draft"))
            .expect("saved");

        store.remove_project(project.id).expect("removed");
        let again = store
            .add_project(&project.path, &project.name)
            .expect("added again");

        let gone = store.plan_draft(project.id).expect_err("old project");
        assert!(matches!(gone, Error::UnknownProject(_)), "{gone}");
        assert_eq!(store.plan_draft(again.id).expect("draft"), None);
    }

    #[test]
    fn a_plan_draft_survives_reopening_the_store() {
        let folder = std::env::temp_dir().join(format!("swarm-store-{}", std::process::id()));
        std::fs::create_dir_all(&folder).expect("folder");
        let database = folder.join("swarm.db");
        let project = {
            let store = Store::open(&database).expect("store");
            let project = store
                .add_project(Path::new("/repo"), "repo")
                .expect("project");
            store
                .set_plan_draft(project.id, Some("draft"))
                .expect("saved");
            project
        };

        let reopened = Store::open(&database).expect("reopened");
        let draft = reopened.plan_draft(project.id);
        std::fs::remove_dir_all(&folder).expect("cleanup");

        assert_eq!(draft.expect("draft").as_deref(), Some("draft"));
    }

    #[test]
    fn a_database_from_before_plan_drafts_keeps_its_projects_with_no_draft() {
        assert!(MIGRATIONS[PLAN_DRAFT_MIGRATION].contains("plan_draft"));
        let connection = Connection::open_in_memory().expect("connection");
        for migration in &MIGRATIONS[..PLAN_DRAFT_MIGRATION] {
            connection.execute_batch(migration).expect("old schema");
        }
        connection
            .pragma_update(
                None,
                "user_version",
                i64::try_from(PLAN_DRAFT_MIGRATION).expect("count"),
            )
            .expect("version");
        connection
            .execute(
                "INSERT INTO projects (path, name, added_at) VALUES ('/repo', 'repo', 1)",
                [],
            )
            .expect("old project");

        let store = Store::migrated(connection).expect("migrated");
        let project = store.list_projects().expect("projects").remove(0);

        assert_eq!(project.name, "repo");
        assert_eq!(store.plan_draft(project.id).expect("draft"), None);
    }

    #[test]
    fn a_database_from_before_branch_sources_is_derived_and_a_new_row_keeps_its_source() {
        let migration = MIGRATIONS
            .iter()
            .position(|migration| migration.contains("branch_source"))
            .expect("migration");
        let connection = Connection::open_in_memory().expect("connection");
        for migration in &MIGRATIONS[..migration] {
            connection.execute_batch(migration).expect("old schema");
        }
        connection
            .pragma_update(
                None,
                "user_version",
                i64::try_from(migration).expect("count"),
            )
            .expect("version");
        connection
            .execute(
                "INSERT INTO projects (path, name, added_at) VALUES ('/repo', 'repo', 1)",
                [],
            )
            .expect("project");
        connection
            .execute(
                "INSERT INTO tasks (project, name, branch, base, worktree, ports, created_at)
                 VALUES (1, 'old', 'swarm/old', 'main', '/repo/.worktrees/old', '', 1)",
                [],
            )
            .expect("task");

        let store = Store::migrated(connection).expect("migrated");
        let added = store
            .add_task(&NewTask {
                name: "kept",
                branch: "feature",
                branch_source: BranchSource::Existing,
                ..new_task(ProjectId(1), &[])
            })
            .expect("added");

        let tasks = store.list_tasks(ProjectId(1)).expect("tasks");
        assert_eq!(tasks[0].branch_source, BranchSource::Derived);
        assert_eq!(added.branch_source, BranchSource::Existing);
        assert_eq!(tasks[1].branch_source, BranchSource::Existing);
    }
}
