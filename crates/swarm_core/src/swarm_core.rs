//! Projects and tasks: git, config, ports and the database rows behind them.
//!
//! No GPUI, no terminal emulator and no socket code: the daemon calls this crate and
//! decides how to start the processes (ADR 0005).

pub mod adapters;
pub mod agents;
pub mod comments;
pub mod config;
pub mod git;
pub mod github;
mod process;
pub mod prompts;
pub mod store;
pub mod story;
pub use swarm_protocol::creatures;
pub mod system_check;
pub mod task;

use std::collections::{HashMap, HashSet};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use swarm_protocol::story::{CodeRef, Story};
use swarm_protocol::{
    AgentChange, AgentId, AgentInfo, AgentLifecycle, AgentRole, BranchSource, CloseCheck,
    CloseStep, CreateTask, DIFF_FILES, DiffStat, ExistingBranch, FileChange, FileDiff, FileTexts,
    FindingCode, GithubStatus, PrLink, ProjectConfigFields, ProjectId, ProjectInfo, ReviewMark,
    ReviewSource, StoryStepCode, StoryView, TaskBranch, TaskBranchList, TaskDiff, TaskId, TaskInfo,
    TerminalId,
};
use swarm_term::ExitStatus;

use crate::config::{ChecksConfig, LoadedConfig, ProjectConfig};
use crate::github::Github;
use crate::store::{NewStory, NewTask, Store, StoredProject, StoredStory};

/// What [`Projects::post_story`] did with a story.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoryPosted {
    /// The story passed and is kept, checked at `commit`.
    Kept { commit: String },
    /// One line per problem. Nothing is kept.
    Refused(Vec<String>),
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("git was not found on this computer")]
    GitMissing,
    #[error("{}", git_message(.command, .stderr))]
    Git { command: String, stderr: String },
    #[error("{}", gh_message(.command, .output))]
    Gh { command: String, output: String },
    #[error("cannot {action}: {source}")]
    Io {
        action: String,
        source: std::io::Error,
    },
    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("cannot encode a database value: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Invalid(String),
    #[error("no project with id {0}")]
    UnknownProject(u64),
    #[error("no free ports left in the configured range")]
    NoFreePorts,
}

fn git_message(command: &str, stderr: &str) -> String {
    if stderr.is_empty() {
        format!("git {command} failed")
    } else {
        format!("git {command} failed: {stderr}")
    }
}

fn gh_message(command: &str, output: &str) -> String {
    if output.is_empty() {
        format!("gh {command} failed")
    } else {
        format!("gh {command} failed: {output}")
    }
}

/// What the daemon needs to run a task's setup script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedTask {
    pub task: TaskInfo,
    /// The script text, when the caller asked for it and the config has one.
    pub setup: Option<String>,
    /// `SWARM_TASK`, `SWARM_PORT` and `SWARM_PORTS`.
    pub env: Vec<(String, String)>,
    /// The create moved the project folder to the base branch, because it had the task
    /// branch checked out.
    pub switched_project_folder: bool,
}

/// Where a worker works, as [`Projects::create_worker`] made it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerCheckout {
    pub project: ProjectId,
    pub task: TaskId,
    /// The unique worker slug.
    pub name: String,
    pub branch: String,
    pub worktree: PathBuf,
    pub ports: Vec<u16>,
}

/// What the daemon needs to run a worker's setup script and start it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedWorker {
    pub agent: AgentInfo,
    /// The project's setup script, when it has one.
    pub setup: Option<String>,
    /// `SWARM_TASK`, `SWARM_PORT` and `SWARM_PORTS`.
    pub env: Vec<(String, String)>,
}

/// How long the teardown script may run before it is killed.
const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(60);

/// What closing a task changed, for the daemon to tell its clients.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosedTask {
    pub task: TaskInfo,
    /// The agents the close ended that were not `Stopped` yet.
    pub stopped: Vec<AgentInfo>,
}

/// Projects and their tasks. Share one value between all clients.
pub struct Projects {
    store: Arc<Mutex<Store>>,
    /// One task is made at a time, so two clients never pick the same name or ports.
    creating: Mutex<()>,
    /// One comment change runs at a time in a task, so a comment is never sent twice.
    comments: comments::TaskLocks,
    /// The diff plans that file text requests reuse for a short time.
    plans: Mutex<Vec<CachedPlan>>,
    /// How many diff plans were built, so a test can tell that a burst built one.
    plans_built: AtomicUsize,
}

/// How long file text requests of one task reuse a diff plan: a burst of requests builds
/// it once.
const PLAN_REUSE: Duration = Duration::from_secs(2);

struct CachedPlan {
    task: TaskId,
    source: ReviewSource,
    built: Instant,
    plan: Arc<DiffPlan>,
}

/// Keeps `plan` as the plan of the task, instead of an older one.
fn store_plan(
    plans: &mut Vec<CachedPlan>,
    task: TaskId,
    source: ReviewSource,
    plan: &Arc<DiffPlan>,
) {
    plans.retain(|cached| !(cached.task == task && cached.source == source));
    plans.push(CachedPlan {
        task,
        source,
        built: Instant::now(),
        plan: Arc::clone(plan),
    });
}

impl Projects {
    pub fn new(store: Arc<Mutex<Store>>) -> Self {
        Self {
            store,
            creating: Mutex::new(()),
            comments: comments::TaskLocks::default(),
            plans: Mutex::new(Vec::new()),
            plans_built: AtomicUsize::new(0),
        }
    }

    /// How many diff plans were built since this value was made.
    pub fn plans_built(&self) -> usize {
        self.plans_built.load(Ordering::Relaxed)
    }

    /// The plan of the task's diff at `HEAD`. Requests that come within [`PLAN_REUSE`] of
    /// each other share one plan; the lock is held while it is built, so a burst of
    /// parallel requests builds it once.
    fn reused_plan(&self, id: TaskId, source: ReviewSource) -> Result<Arc<DiffPlan>, Error> {
        let mut plans = lock(&self.plans);
        plans.retain(|cached| cached.built.elapsed() < PLAN_REUSE);

        if let Some(cached) = plans
            .iter()
            .find(|cached| cached.task == id && cached.source == source)
        {
            return Ok(Arc::clone(&cached.plan));
        }

        let plan = Arc::new(self.plan_diff(id, source, None)?);
        self.plans_built.fetch_add(1, Ordering::Relaxed);
        store_plan(&mut plans, id, source, &plan);

        Ok(plan)
    }

    /// A diff of the task at `HEAD` just read the plan fresh: later file text requests
    /// take it instead of the older one.
    fn keep_plan(&self, id: TaskId, source: ReviewSource, plan: &Arc<DiffPlan>) {
        store_plan(&mut lock(&self.plans), id, source, plan);
    }

    pub fn list(&self) -> Result<Vec<ProjectInfo>, Error> {
        let stored = lock(&self.store).list_projects()?;

        stored
            .into_iter()
            .map(|project| self.info(project))
            .collect()
    }

    /// `path` may be any folder inside a repository.
    pub fn add(&self, path: &Path) -> Result<ProjectInfo, Error> {
        let root = git::repository_root(path)?;
        let name = root.file_name().map_or_else(
            || "project".to_owned(),
            |name| name.to_string_lossy().into_owned(),
        );

        let project = lock(&self.store).add_project(&root, &name)?;

        self.info(project)
    }

    /// The open tasks of the project, oldest first. Fails when the project is unknown.
    pub fn open_tasks(&self, project: ProjectId) -> Result<Vec<TaskInfo>, Error> {
        let store = lock(&self.store);
        if store.project(project)?.is_none() {
            return Err(Error::UnknownProject(project.0));
        }

        store.list_tasks(project)
    }

    /// Returns once every task, worker and Start orchestrator that was being made has been
    /// recorded. Whoever sets a guard that stops new ones calls it next, so what it reads
    /// after includes all that began before the guard.
    pub fn wait_for_creations(&self) {
        drop(lock(&self.creating));
    }

    /// Forgets the project and its closed tasks. Nothing on disk changes: the files,
    /// branches and worktrees stay. Refuses while a task is open, which the caller closed
    /// before; no task is made while it runs.
    pub fn remove(&self, project: ProjectId) -> Result<(), Error> {
        let _creating = lock(&self.creating);

        lock(&self.store).remove_project(project)
    }

    pub fn set_setup_terminal(
        &self,
        task: TaskId,
        terminal: Option<TerminalId>,
    ) -> Result<(), Error> {
        lock(&self.store).set_setup_terminal(task, terminal)
    }

    /// Records how the setup script ended and clears its terminal.
    pub fn finish_setup(&self, task: TaskId, exit: Option<&ExitStatus>) -> Result<(), Error> {
        lock(&self.store).finish_setup(task, exit)
    }

    /// Undoes [`Projects::create_task`] for a task that never started: removes its
    /// worktree, branch and row, which frees its ports. A branch that existed before the
    /// task stays; with `switched_project_folder` the project folder goes back to it.
    pub fn discard_task(&self, task: &TaskInfo, switched_project_folder: bool) {
        let _creating = lock(&self.creating);

        if let Some(root) = self.project_root(task.project) {
            let existing = task.branch_source == BranchSource::Existing;
            remove_task_leftovers(&root, &task.branch, &task.worktree, !existing);

            if switched_project_folder && let Err(error) = git::switch_branch(&root, &task.branch) {
                log::error!(
                    "cannot switch the project folder back to {}: {error}",
                    task.branch
                );
            }
        }
        if let Err(error) = lock(&self.store).delete_task(task.id) {
            log::error!("cannot delete task {}: {error}", task.id.0);
        }
    }

    /// Undoes [`Projects::create_worker`] for a worker that never started: removes its
    /// worktree, branch and row, which frees its ports.
    /// A worker in the task worktree only loses its row.
    pub fn discard_worker(&self, worker: &AgentInfo) {
        let _creating = lock(&self.creating);

        if !self.shares_task_worktree(worker)
            && let Some(root) = self.project_root(worker.project)
        {
            remove_task_leftovers(&root, &worker.branch, &worker.worktree, true);
        }
        if let Err(error) = lock(&self.store).delete_agent(worker.id) {
            log::error!("cannot delete agent {}: {error}", worker.id.0);
        }
    }

    /// True for a worker with its own worktree whose work the task branch does not have
    /// yet: commits that are not merged, or uncommitted files.
    pub fn has_unmerged_work(&self, worker: &AgentInfo) -> Result<bool, Error> {
        let Some(task) = worker.task else {
            return Ok(false);
        };
        let task = self.task(task)?;
        if task.worktree == worker.worktree {
            return Ok(false);
        }

        Ok(unmerged_section(&task, worker)?.is_some())
    }

    /// True for a worker that works in its task's worktree.
    fn shares_task_worktree(&self, worker: &AgentInfo) -> bool {
        let Some(task) = worker.task else {
            return false;
        };

        match lock(&self.store).task(task) {
            Ok(task) => task.is_some_and(|task| task.worktree == worker.worktree),
            Err(error) => {
                log::error!("cannot find task {}: {error}", task.0);

                true
            }
        }
    }

    fn project_root(&self, project: ProjectId) -> Option<PathBuf> {
        match lock(&self.store).project(project) {
            Ok(project) => project.map(|project| project.path),
            Err(error) => {
                log::error!("cannot find project {}: {error}", project.0);

                None
            }
        }
    }

    /// The ports a worker or orchestrator reserved, as `SWARM_PORT`.
    pub fn agent_env(&self, agent: &AgentInfo) -> Result<Vec<(String, String)>, Error> {
        let store = lock(&self.store);

        let ports = match agent.task {
            Some(task) if agent.role == AgentRole::Orchestrator => {
                store.task(task)?.map(|task| task.ports).unwrap_or_default()
            }
            _ => store.agent_ports(agent.id)?,
        };

        Ok(match agent.task {
            Some(task) => ports_env(task, &ports),
            None => Vec::new(),
        })
    }

    /// The project's running agent of `role` (a Start orchestrator or a grill agent),
    /// or the one `register` makes in the project root on the base branch. The flag is
    /// true for a new one. Only one runs per project, even when two callers ask at once.
    pub fn start_agent_or(
        &self,
        project: ProjectId,
        role: AgentRole,
        register: impl FnOnce(&Path, &str) -> Result<AgentInfo, Error>,
    ) -> Result<(AgentInfo, bool), Error> {
        let _creating = lock(&self.creating);

        let stored = lock(&self.store)
            .project(project)?
            .ok_or(Error::UnknownProject(project.0))?;
        if let Some(agent) = lock(&self.store).project_agent(project, role)? {
            return Ok((agent, false));
        }

        let LoadedConfig { config, .. } = config::load(&stored.path);
        let base = git::default_base_branch(&stored.path, config.worktrees.base_branch.as_deref());

        Ok((register(&stored.path, &base)?, true))
    }

    /// Makes the task branch (or checks out an existing one) and task worktree, copies
    /// files, reserves ports and records the task. Nothing is left behind when a step
    /// fails. `branch_prefix` starts the name of a new branch the request does not name.
    pub fn create_task(
        &self,
        request: &CreateTask,
        branch_prefix: &str,
    ) -> Result<PreparedTask, Error> {
        self.create_task_by(request, None, branch_prefix)
    }

    /// Like [`Projects::create_task`]; the row records `created_by`, the Start
    /// orchestrator that asked for the task.
    pub fn create_task_by(
        &self,
        request: &CreateTask,
        created_by: Option<AgentId>,
        branch_prefix: &str,
    ) -> Result<PreparedTask, Error> {
        let _creating = lock(&self.creating);

        let project = lock(&self.store)
            .project(request.project)?
            .ok_or(Error::UnknownProject(request.project.0))?;
        let root = project.path;

        let LoadedConfig { config, error } = config::load(&root);
        if let Some(error) = error {
            return Err(Error::Invalid(format!(
                "the project config has a problem: {error}"
            )));
        }

        let folder = root.join(&config.worktrees.folder);
        task::create_folder_inside(&root, &folder)?;

        let plan = match &request.branch {
            TaskBranch::New { name, from } => Self::plan_new_branch(
                request,
                &root,
                &config,
                &folder,
                name.as_deref(),
                from.as_deref(),
                branch_prefix,
            )?,
            TaskBranch::Existing {
                name,
                switch_project_folder,
            } => self.plan_existing_branch(
                request,
                &root,
                &config,
                &folder,
                name,
                *switch_project_folder,
            )?,
        };

        self.make_task(&root, &config, request, &plan, created_by)
    }

    fn plan_new_branch(
        request: &CreateTask,
        root: &Path,
        config: &ProjectConfig,
        folder: &Path,
        custom_branch: Option<&str>,
        from: Option<&str>,
        branch_prefix: &str,
    ) -> Result<TaskPlan, Error> {
        let default_base =
            || git::default_base_branch(root, config.worktrees.base_branch.as_deref());

        let base = match from {
            Some(from) => from.to_owned(),
            None => default_base(),
        };
        git::verify_start_point(root, &base)?;
        let pr_base = match from {
            Some(from) if git::origin_has_branch(root, from).unwrap_or(false) => from.to_owned(),
            _ => default_base(),
        };

        let custom_branch = custom_branch.map(str::trim).filter(|name| !name.is_empty());
        if let Some(branch) = custom_branch {
            git::check_branch_name(root, branch)?;
            if git::branch_exists(root, branch)? {
                return Err(Error::Invalid(format!(
                    "the branch {branch:?} already exists"
                )));
            }
        }

        let taken = |candidate: &str| {
            let worktree = folder.join(candidate);

            Ok(worktree.symlink_metadata().is_ok()
                || (custom_branch.is_none()
                    && git::branch_exists(root, &format!("{branch_prefix}{candidate}"))?))
        };

        // A task without a name is named after a creature, like its branch.
        let (name, slug) = match request.name.trim() {
            "" => {
                let slug = creatures::pick_slug(creatures::random_seed(), &taken)?;

                (slug.clone(), slug)
            }
            // A creature name that is taken (the field's suggestion went stale) gets another
            // creature, not a number.
            given if creatures::is_creature_slug(given) && taken(given)? => {
                let slug = creatures::pick_slug(creatures::random_seed(), &taken)?;

                (slug.clone(), slug)
            }
            given => (
                given.to_owned(),
                task::first_free_slug(&task::slug(given)?, taken)?,
            ),
        };

        let branch = if let Some(branch) = custom_branch {
            branch.to_owned()
        } else {
            let branch = format!("{branch_prefix}{slug}");
            check_derived_branch(root, branch_prefix, &branch)?;

            branch
        };

        Ok(TaskPlan {
            name,
            branch,
            base: base.clone(),
            pr_base,
            worktree: folder.join(&slug),
            branch_source: if custom_branch.is_some() {
                BranchSource::Custom
            } else {
                BranchSource::Derived
            },
            origin: BranchOrigin::New { from: base },
            switch_project_folder_to: None,
        })
    }

    fn plan_existing_branch(
        &self,
        request: &CreateTask,
        root: &Path,
        config: &ProjectConfig,
        folder: &Path,
        name: &str,
        switch_project_folder: bool,
    ) -> Result<TaskPlan, Error> {
        let name = name.trim();
        if name.starts_with('-') {
            return Err(Error::Invalid(format!(
                "the branch {name:?} must not start with \"-\""
            )));
        }

        let base = git::default_base_branch(root, config.worktrees.base_branch.as_deref());
        if name == base {
            return Err(Error::Invalid(
                "the base branch cannot be a task branch".into(),
            ));
        }

        if let Some(task) = self
            .open_tasks(request.project)?
            .iter()
            .find(|task| task.branch == name)
        {
            return Err(Error::Invalid(format!(
                "the branch {name:?} belongs to the task {:?}",
                task.name
            )));
        }

        let local = git::branch_exists(root, name)?;
        let remote = !local && git::origin_has_branch(root, name)?;
        if !local && !remote {
            return Err(Error::Invalid(format!(
                "{name:?} is not a branch in this project"
            )));
        }

        let mut switch_project_folder_to = None;
        if local && let Some(path) = git::worktree_branches(root)?.get(name) {
            if same_path(path, root) {
                if !switch_project_folder {
                    return Err(Error::Invalid(format!(
                        "{name:?} is checked out in the project folder"
                    )));
                }
                if git::tracked_changes(root)? > 0 {
                    return Err(Error::Invalid(format!(
                        "the project folder has uncommitted changes, so it stays on {name:?}"
                    )));
                }

                switch_project_folder_to = Some(base.clone());
            } else {
                return Err(Error::Invalid(format!(
                    "{name:?} is checked out in {}",
                    path.display()
                )));
            }
        }

        let task_name = match request.name.trim() {
            "" => name,
            given => given,
        };
        let slug = task::first_free_slug(&task::slug(task_name)?, |candidate| {
            Ok(folder.join(candidate).symlink_metadata().is_ok())
        })?;

        Ok(TaskPlan {
            name: task_name.to_owned(),
            branch: name.to_owned(),
            base: base.clone(),
            pr_base: base,
            worktree: folder.join(slug),
            branch_source: BranchSource::Existing,
            origin: if local {
                BranchOrigin::Local
            } else {
                BranchOrigin::Remote
            },
            switch_project_folder_to,
        })
    }

    /// The steps both kinds of task share: ports, worktree, record. Undoes what it did
    /// when a step fails.
    fn make_task(
        &self,
        root: &Path,
        config: &ProjectConfig,
        request: &CreateTask,
        plan: &TaskPlan,
        created_by: Option<AgentId>,
    ) -> Result<PreparedTask, Error> {
        let ports = self.reserve_ports(config)?;

        let folder_line = format!("/{}/", config.worktrees.folder.trim_matches('/'));
        git::add_exclude_line(root, &folder_line)?;

        let switched = match &plan.switch_project_folder_to {
            Some(base) => {
                git::switch_branch(root, base)?;
                true
            }
            None => false,
        };
        let restore_project_folder = || {
            if switched && let Err(error) = git::switch_branch(root, &plan.branch) {
                log::error!(
                    "cannot switch the project folder back to {}: {error}",
                    plan.branch
                );
            }
        };

        let added = match &plan.origin {
            BranchOrigin::New { from } => {
                git::worktree_add(root, &plan.branch, &plan.worktree, from)
            }
            BranchOrigin::Local => git::worktree_add_existing(root, &plan.branch, &plan.worktree),
            BranchOrigin::Remote => git::worktree_add_tracking(root, &plan.branch, &plan.worktree),
        };
        if let Err(error) = added {
            restore_project_folder();

            return Err(error);
        }

        let recorded = self.record(
            root,
            config,
            request,
            &TaskNames {
                name: &plan.name,
                branch: &plan.branch,
                base: &plan.base,
                pr_base: &plan.pr_base,
                branch_source: plan.branch_source,
            },
            &plan.worktree,
            &ports,
            created_by,
        );
        let task = match recorded {
            Ok(task) => task,
            Err(error) => {
                // A local branch that existed before the task stays.
                let delete_branch = !matches!(plan.origin, BranchOrigin::Local);
                remove_task_leftovers(root, &plan.branch, &plan.worktree, delete_branch);
                restore_project_folder();

                return Err(error);
            }
        };

        let setup = (request.run_setup && !config.worktrees.setup.trim().is_empty())
            .then(|| config.worktrees.setup.clone());
        let env = task_env(&task);

        Ok(PreparedTask {
            task,
            setup,
            env,
            switched_project_folder: switched,
        })
    }

    /// Renames an open task and, when its branch was derived from its name
    /// (`<branch_prefix><slug>`), its branch too (`git branch -m` in the task worktree).
    /// A typed or existing branch keeps its name. The worktree folder keeps its name, because agent
    /// sessions are stored by folder. A branch rename is refused when the task has a pull
    /// request or its branch was pushed. Refused as well when another open task or a
    /// branch has the name, or when the name makes no branch name.
    pub fn rename_task(
        &self,
        id: TaskId,
        name: &str,
        branch_prefix: &str,
    ) -> Result<TaskInfo, Error> {
        let _creating = lock(&self.creating);

        let name = name.trim();
        let slug = task::slug(name)?;

        let task = self.task(id)?;
        let root = self
            .project_root(task.project)
            .ok_or(Error::UnknownProject(task.project.0))?;

        let renames_branch = task.branch_source == BranchSource::Derived;
        let branch = if renames_branch {
            format!("{branch_prefix}{slug}")
        } else {
            task.branch.clone()
        };
        let renames_branch = renames_branch && branch != task.branch;

        if renames_branch {
            check_derived_branch(&root, branch_prefix, &branch)?;

            if task.pull_request.is_some() {
                return Err(Error::Invalid(
                    "the task has a pull request, so its name stays".to_owned(),
                ));
            }
            if git::tracks_own_name(&root, &task.branch)?
                || git::origin_has_branch(&root, &task.branch)?
            {
                return Err(Error::Invalid(
                    "the branch was pushed, so its name stays".to_owned(),
                ));
            }
        }

        let others = self.open_tasks(task.project)?;
        let used = others.iter().any(|other| {
            other.id != task.id
                && ((renames_branch && other.branch == branch)
                    || other.name.eq_ignore_ascii_case(name))
        });
        if used || (renames_branch && git::branch_exists(&root, &branch)?) {
            return Err(Error::Invalid(format!("the name {name:?} is taken")));
        }

        if renames_branch {
            git::rename_branch(&task.worktree, &task.branch, &branch)?;
        }
        if let Err(error) = lock(&self.store).rename_task(id, name, &branch) {
            if renames_branch
                && let Err(undo) = git::rename_branch(&task.worktree, &branch, &task.branch)
            {
                log::error!("cannot undo the rename of branch {branch}: {undo}");
            }

            return Err(error);
        }

        self.task(id)
    }

    /// Adds a worker that works in the task worktree on the task branch. Nothing is
    /// made on disk and no setup script runs: the task worktree ran it already.
    /// `register` records the worker's agent row.
    pub fn create_shared_worker(
        &self,
        task: &TaskInfo,
        name: &str,
        register: impl FnOnce(&WorkerCheckout) -> Result<AgentInfo, Error>,
    ) -> Result<PreparedWorker, Error> {
        let _creating = lock(&self.creating);

        let worker_slug = self.free_worker_slug(task, name)?;
        let base_commit = git::commit_of(&task.worktree, &task.branch)?;

        let checkout = WorkerCheckout {
            project: task.project,
            task: task.id,
            name: worker_slug,
            branch: task.branch.clone(),
            worktree: task.worktree.clone(),
            ports: task.ports.clone(),
        };
        let agent = register(&checkout)?;

        if let Err(error) = lock(&self.store).set_base_commit(agent.id, &base_commit) {
            log::warn!("cannot record where worker {} started: {error}", agent.id.0);
        }

        let env = ports_env(task.id, &checkout.ports);

        Ok(PreparedWorker {
            agent,
            setup: None,
            env,
        })
    }

    /// The slug of `name`, when no worker of the task has it yet.
    fn free_worker_slug(&self, task: &TaskInfo, name: &str) -> Result<String, Error> {
        let worker_slug = task::slug(name).map_err(|_| {
            Error::Invalid(format!("the worker name {name:?} has no letters or digits"))
        })?;
        let taken = lock(&self.store)
            .list_agents(task.id)?
            .iter()
            .any(|agent| agent.role == AgentRole::Worker && agent.name == worker_slug);
        if taken {
            return Err(Error::Invalid(format!(
                "this task already has a worker named {worker_slug}"
            )));
        }

        Ok(worker_slug)
    }

    /// Makes a worker's branch (from the task branch) and worktree, copies files and
    /// reserves ports. `register` records the worker's agent row while ports are still
    /// held; nothing is left behind when a step or `register` fails.
    pub fn create_worker(
        &self,
        task: &TaskInfo,
        name: &str,
        register: impl FnOnce(&WorkerCheckout) -> Result<AgentInfo, Error>,
    ) -> Result<PreparedWorker, Error> {
        let _creating = lock(&self.creating);

        let project = lock(&self.store)
            .project(task.project)?
            .ok_or(Error::UnknownProject(task.project.0))?;
        let root = project.path;

        let LoadedConfig { config, error } = config::load(&root);
        if let Some(error) = error {
            return Err(Error::Invalid(format!(
                "the project config has a problem: {error}"
            )));
        }

        let worker_slug = self.free_worker_slug(task, name)?;

        let task_slug = task
            .worktree
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .ok_or_else(|| Error::Invalid("the task worktree has no name".to_owned()))?;
        let folder = root.join(&config.worktrees.folder);
        task::create_folder_inside(&root, &folder)?;

        let branch = format!("{}--{worker_slug}", task.branch);
        let worktree = folder.join(format!("{task_slug}--{worker_slug}"));
        if worktree.symlink_metadata().is_ok() || git::branch_exists(&root, &branch)? {
            return Err(Error::Invalid(format!(
                "the branch or folder for worker {worker_slug} exists already"
            )));
        }
        git::verify_start_point(&root, &task.branch)?;
        let base_commit = git::commit_of(&root, &task.branch)?;

        let ports = self.reserve_ports(&config)?;

        git::worktree_add(&root, &branch, &worktree, &base_commit)?;

        let checkout = WorkerCheckout {
            project: task.project,
            task: task.id,
            name: worker_slug,
            branch,
            worktree,
            ports,
        };
        let recorded = task::copy_files(&root, &checkout.worktree, &config.worktrees.copy)
            .and_then(|()| register(&checkout));
        let agent = match recorded {
            Ok(agent) => agent,
            Err(error) => {
                remove_task_leftovers(&root, &checkout.branch, &checkout.worktree, true);

                return Err(error);
            }
        };

        if let Err(error) = lock(&self.store).set_base_commit(agent.id, &base_commit) {
            log::warn!(
                "cannot record where worker {} branched: {error}",
                agent.id.0
            );
        }

        let setup =
            (!config.worktrees.setup.trim().is_empty()).then(|| config.worktrees.setup.clone());
        let env = ports_env(task.id, &checkout.ports);

        Ok(PreparedWorker { agent, setup, env })
    }

    /// What each agent changed in its worktree since it branched off. An agent whose
    /// changes cannot be read is left out: a Start orchestrator, an unknown agent, a
    /// missing worktree or a git failure.
    pub fn agent_changes(&self, agents: &[AgentId]) -> Vec<AgentChange> {
        agents
            .iter()
            .filter_map(|id| match self.agent_change(*id) {
                Ok(change) => change,
                Err(error) => {
                    log::debug!("cannot read the changes of agent {}: {error}", id.0);

                    None
                }
            })
            .collect()
    }

    fn agent_change(&self, id: AgentId) -> Result<Option<AgentChange>, Error> {
        // The store lock is gone before git runs.
        let (agent, worker_base, task_base, task_branch, task_worktree) = {
            let store = lock(&self.store);
            let Some(agent) = store.agent(id)?.map(|stored| stored.info) else {
                return Ok(None);
            };
            let worker_base = store.base_commit(id)?;
            let task = match agent.task {
                Some(task) => store.task(task)?,
                None => None,
            };
            let task_base = task.as_ref().map(|task| task.base.clone());
            let task_worktree = task.as_ref().map(|task| task.worktree.clone());
            let task_branch = task.map(|task| task.branch);

            (agent, worker_base, task_base, task_branch, task_worktree)
        };

        if !agent.worktree.is_dir() {
            return Ok(None);
        }

        let shared = agent.role == AgentRole::Worker
            && task_worktree.as_deref() == Some(agent.worktree.as_path());
        if shared {
            // The worktree holds other agents' work too, so only its commits count.
            let Some(base) = worker_base else {
                return Ok(None);
            };

            let (stat, files) = git::trailer_stat(&agent.worktree, &base, &agent.name)?;

            return Ok(Some(AgentChange {
                agent: id,
                stat,
                files,
            }));
        }

        let base = match agent.role {
            AgentRole::Worker => match (worker_base, task_branch) {
                (Some(base), _) => Some(base),
                // Made before the base commit was recorded.
                (None, Some(branch)) => Some(git::merge_base(&agent.worktree, &branch)?),
                (None, None) => None,
            },
            AgentRole::Orchestrator => match task_base {
                Some(base) => Some(git::merge_base(&agent.worktree, &base)?),
                None => None,
            },
            AgentRole::StartOrchestrator | AgentRole::Grill => None,
        };
        let Some(base) = base else {
            return Ok(None);
        };

        let (stat, files) = git::diff_files(&agent.worktree, &base)?;

        Ok(Some(AgentChange {
            agent: id,
            stat,
            files,
        }))
    }

    /// An open task. Unknown and closed tasks are errors.
    pub fn task(&self, id: TaskId) -> Result<TaskInfo, Error> {
        let mut task = lock(&self.store)
            .task(id)?
            .ok_or_else(|| Error::Invalid(format!("no open task with id {}", id.0)))?;
        self.fill_pr_base(&mut task);

        Ok(task)
    }

    /// A task from before `pr_base` was recorded gets the project's base branch.
    fn fill_pr_base(&self, task: &mut TaskInfo) {
        if !task.pr_base.is_empty() {
            return;
        }

        task.pr_base = match self.project_root(task.project) {
            Some(root) => project_base_branch(&root),
            None => task.base.clone(),
        };
    }

    /// The changes of a task. `Merged` is the commits of the task branch since it left
    /// its base. `Live` is the task worktree as it is now, and adds each worker with its
    /// own worktree that is not merged yet. A folded file comes without its lines, see
    /// [`Projects::file_hunks`].
    pub fn task_diff(&self, id: TaskId, source: ReviewSource) -> Result<TaskDiff, Error> {
        self.diff_at(id, source, None)
    }

    /// One file of the task diff with its lines, also when it is folded. It has the agent,
    /// digest and counts of [`Projects::task_diff`], and the caps of a diff apply to it
    /// alone. The exception is an untracked file that the full diff left out, because it
    /// came after the cap on untracked files or after the byte budget ran out: this read
    /// takes it in full, so its digest, counts and fold can differ.
    ///
    /// `path` is the lossy [`FileDiff::path`]. `None` when the diff of `worktree` does not
    /// hold it, or when more than one changed path has that lossy form.
    pub fn file_hunks(
        &self,
        id: TaskId,
        source: ReviewSource,
        worktree: &Path,
        path: &Path,
    ) -> Result<Option<FileDiff>, Error> {
        let plan = self.plan_diff(id, source, None)?;
        let Some(section) = plan
            .sections
            .iter()
            .find(|section| section.worktree == worktree)
        else {
            return Ok(None);
        };

        let Some(mut file) = git::worktree_file(
            &section.worktree,
            &section.base,
            section.tip(&plan.head),
            scope_of(source),
            path,
            &mut git::DiffBudget::default(),
        )?
        else {
            return Ok(None);
        };

        let names = unique_names(&plan.agents);
        let authors = authors(section, &plan.head, source, &names)?;
        file.diff.agent = authors.of(&file.raw_path);

        Ok(Some(file.diff))
    }

    /// The lines of a file on the old side (the base) and the new side (the commit
    /// `Merged` reads, or the worktree for `Live`), for syntax highlighting. A side is
    /// `None` when the file is missing there, binary, over 1 MB or unreadable. `path` is
    /// the [`FileDiff::path`] and must stay inside the worktree.
    pub fn file_texts(
        &self,
        id: TaskId,
        source: ReviewSource,
        worktree: &Path,
        path: &Path,
    ) -> Result<FileTexts, Error> {
        let inside = path
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)));
        if !inside {
            return Ok(FileTexts::default());
        }

        let plan = self.reused_plan(id, source)?;
        let Some(section) = plan
            .sections
            .iter()
            .find(|section| section.worktree == worktree)
        else {
            return Ok(FileTexts::default());
        };

        let old = git::blob_lines(&section.worktree, &section.base, path)?;
        let new = match source {
            ReviewSource::Live => git::working_file_lines(&section.worktree, path),
            ReviewSource::Merged => {
                git::blob_lines(&section.worktree, section.tip(&plan.head), path)?
            }
        };

        Ok(FileTexts { old, new })
    }

    /// Like [`Projects::task_diff`]. With `commit`, `Merged` reads that commit instead of
    /// the current `HEAD` of the task worktree.
    fn diff_at(
        &self,
        id: TaskId,
        source: ReviewSource,
        commit: Option<&str>,
    ) -> Result<TaskDiff, Error> {
        let plan = Arc::new(self.plan_diff(id, source, commit)?);
        if commit.is_none() {
            self.keep_plan(id, source, &plan);
        }

        let scope = scope_of(source);
        let names = unique_names(&plan.agents);
        let mut budget = git::DiffBudget::default();
        let mut fingerprint = git::Fingerprint::default();
        fingerprint.write(&[match source {
            ReviewSource::Live => 1,
            ReviewSource::Merged => 2,
        }]);

        let (mut stat, mut files) = (DiffStat::default(), Vec::new());
        for section in &plan.sections {
            let changed = match git::worktree_diff(
                &section.worktree,
                &section.base,
                section.tip(&plan.head),
                scope,
                &mut budget,
            ) {
                Ok(changed) => changed,
                Err(error) if section.owner.is_some() => {
                    log::warn!("cannot read {}: {error}", section.worktree.display());

                    continue;
                }
                Err(error) => return Err(error),
            };
            let authors = authors(section, &plan.head, source, &names)?;

            for mut file in changed {
                fingerprint.write_text(section.worktree.as_os_str().as_bytes());
                fingerprint.write_text(&file.raw_path);
                fingerprint.write(&[match file.diff.change {
                    FileChange::Added => 1,
                    FileChange::Modified => 2,
                    FileChange::Deleted => 3,
                }]);
                fingerprint.write_u64(file.diff.digest);

                stat.files = stat.files.saturating_add(1);
                stat.additions = stat.additions.saturating_add(file.diff.additions);
                stat.deletions = stat.deletions.saturating_add(file.diff.deletions);

                file.diff.agent = authors.of(&file.raw_path);
                if files.len() < DIFF_FILES {
                    files.push(file.diff);
                }
            }
        }

        Ok(TaskDiff {
            task: id,
            source,
            fingerprint: fingerprint.finish(),
            head: plan.head.clone(),
            stat,
            files,
        })
    }

    /// The sections a diff of the task reads, in the order it lists them.
    fn plan_diff(
        &self,
        id: TaskId,
        source: ReviewSource,
        commit: Option<&str>,
    ) -> Result<DiffPlan, Error> {
        // The store lock is gone before git runs.
        let (task, agents) = {
            let store = lock(&self.store);
            let task = store
                .task(id)?
                .ok_or_else(|| Error::Invalid(format!("no open task with id {}", id.0)))?;
            let agents = store.list_agents(id)?;

            (task, agents)
        };

        if !task.worktree.is_dir() {
            return Err(Error::Invalid(format!(
                "the task worktree {} is missing",
                task.worktree.display()
            )));
        }

        let head = match commit {
            Some(commit) => commit.to_owned(),
            None => git::commit_of(&task.worktree, "HEAD")?,
        };
        let base = git::merge_base_at(&task.worktree, &head, &task.base)?;
        let mut sections = vec![Section {
            worktree: task.worktree.clone(),
            base,
            owner: None,
        }];

        if source == ReviewSource::Live {
            for worker in agents
                .iter()
                .filter(|agent| agent.role == AgentRole::Worker)
                .filter(|worker| worker.worktree != task.worktree && worker.worktree.is_dir())
            {
                match unmerged_section(&task, worker) {
                    Ok(section) => sections.extend(section),
                    Err(error) => {
                        log::warn!("cannot review worker {}: {error}", worker.name);
                    }
                }
            }
        }
        sections.sort_by(|one, other| {
            one.worktree
                .as_os_str()
                .as_bytes()
                .cmp(other.worktree.as_os_str().as_bytes())
        });

        Ok(DiffPlan {
            agents,
            head,
            sections,
        })
    }

    /// Stores the approval when the Merged diff still has this fingerprint and no comment
    /// of the task is pending.
    pub fn approve(&self, id: TaskId, fingerprint: u64) -> Result<TaskInfo, Error> {
        let current = self.task_diff(id, ReviewSource::Merged)?;
        if current.fingerprint != fingerprint {
            return Err(Error::Invalid(
                "the changes changed since you reviewed them".to_owned(),
            ));
        }

        let _guard = self.comments.lock(id);
        if !self.pending_comments(id)?.is_empty() {
            return Err(Error::Invalid("comments are pending".to_owned()));
        }

        lock(&self.store).set_approved(id, fingerprint)?;

        self.task(id)
    }

    /// The open tasks the user approved whose approval still counts, in every project.
    pub fn approved_tasks(&self) -> Result<Vec<TaskInfo>, Error> {
        let store = lock(&self.store);
        let mut approved = Vec::new();

        for project in store.list_projects()? {
            approved.extend(
                store
                    .list_tasks(project.id)?
                    .into_iter()
                    .filter(|task| task.approved.is_some() && !task.approval_stale),
            );
        }

        Ok(approved)
    }

    /// Marks the approval as outdated when the Merged diff is no longer the approved one.
    /// Returns the task when it just went stale, `None` when nothing changed.
    pub fn reset_stale_approval(&self, id: TaskId) -> Result<Option<TaskInfo>, Error> {
        let task = self.task(id)?;
        let Some(approved) = task.approved.filter(|_| !task.approval_stale) else {
            return Ok(None);
        };

        let current = self.task_diff(id, ReviewSource::Merged)?;
        if current.fingerprint == approved {
            return Ok(None);
        }

        let marked = lock(&self.store).set_approval_stale(id, approved)?;

        if marked {
            self.task(id).map(Some)
        } else {
            Ok(None)
        }
    }

    /// The viewed and folded marks the user made in Review.
    pub fn review_marks(&self, id: TaskId) -> Result<Vec<ReviewMark>, Error> {
        lock(&self.store).review_marks(id)
    }

    /// Replaces the marks of the task.
    pub fn set_review_marks(&self, id: TaskId, marks: &[ReviewMark]) -> Result<(), Error> {
        lock(&self.store).set_review_marks(id, marks)
    }

    /// Checks a story against the Merged diff at the task's HEAD and keeps it when it passes.
    pub fn post_story(
        &self,
        task: TaskId,
        agent: AgentId,
        json: &str,
    ) -> Result<StoryPosted, Error> {
        let story = match story::parse(json) {
            Ok(story) => story,
            Err(problem) => return Ok(StoryPosted::Refused(vec![problem])),
        };

        let (base, head) = self.merged_range(task)?;
        let worktree = self.task(task)?.worktree;

        let changes = git::changed_files(&worktree, &base, &head)?;
        if changes.is_empty() {
            return Ok(StoryPosted::Refused(vec![
                "no changes: the Merged diff is empty".to_owned(),
            ]));
        }

        let problems = story::check(&story, &changes, &mut |path| {
            git::blob_shape(&worktree, &head, path)
        })?;
        if !problems.is_empty() {
            return Ok(StoryPosted::Refused(problems));
        }

        let fingerprint = self
            .diff_at(task, ReviewSource::Merged, Some(&head))?
            .fingerprint;
        lock(&self.store).set_story(&NewStory {
            task,
            commit: &head,
            fingerprint,
            json,
            agent,
        })?;

        Ok(StoryPosted::Kept { commit: head })
    }

    /// The base and the head commit of the Merged changes of the task.
    pub fn merged_range(&self, task: TaskId) -> Result<(String, String), Error> {
        let plan = self.plan_diff(task, ReviewSource::Merged, None)?;
        let section = plan
            .sections
            .first()
            .ok_or_else(|| Error::Invalid("the task has no worktree to read".to_owned()))?;

        Ok((section.base.clone(), plan.head))
    }

    /// The story of the task with the code of each step at the Merged head. Ranges move
    /// with the lines they point at; a step with a changed line is stale. `None` without
    /// a story.
    pub fn story_view(&self, task: TaskId) -> Result<Option<StoryView>, Error> {
        let stored = lock(&self.store).story(task)?;
        let Some(stored) = stored else {
            return Ok(None);
        };

        let parsed: Story = serde_json::from_str(&stored.json)
            .map_err(|error| Error::Invalid(format!("the stored story is invalid: {error}")))?;

        let info = self.task(task)?;
        let (base, head) = self.merged_range(task)?;

        let mut remap = story::Mapper::new(&info.worktree, &stored.commit, &head);
        let mut covers = story::Covers::default();
        let mut files: HashMap<String, story::StoryFile> = HashMap::new();
        let mut steps = Vec::new();
        for step in parsed.flows.iter().flat_map(|flow| &flow.steps) {
            let mut digest = git::Fingerprint::default();
            let (mut changed, mut stale) = (false, false);
            let mut blocks = Vec::new();

            for code in &step.code {
                if !files.contains_key(&code.path) {
                    let file = story::StoryFile::read(&info.worktree, &base, &head, &code.path)?;
                    files.insert(code.path.clone(), file);
                }
                let Some(file) = files.get(&code.path) else {
                    continue;
                };

                let mapped = remap.map(&code.path, code.lines, file.line_count())?;
                stale |= mapped.stale;
                match mapped.lines {
                    Some([first, last]) => covers.add_range(&code.path, first, last),
                    None => covers.add_whole(&code.path),
                }

                let (block, block_changed) =
                    story::story_block(&code.path, mapped.lines, file, &mut digest);
                changed |= block_changed;
                blocks.push(block);
            }

            steps.push(StoryStepCode {
                id: step.id.clone(),
                digest: digest.finish(),
                changed,
                stale,
                blocks,
            });
        }

        let mut findings = Vec::new();
        for finding in &parsed.findings {
            let mut code = Vec::new();

            for found in &finding.code {
                if !files.contains_key(&found.path) {
                    let file = story::StoryFile::read(&info.worktree, &base, &head, &found.path)?;
                    files.insert(found.path.clone(), file);
                }
                let length = files
                    .get(&found.path)
                    .and_then(story::StoryFile::line_count);
                let mapped = remap.map(&found.path, found.lines, length)?;

                code.push(CodeRef {
                    path: found.path.clone(),
                    lines: mapped.lines,
                });
            }

            findings.push(FindingCode {
                id: finding.id.clone(),
                code,
            });
        }

        let not_in_story = if head == stored.commit {
            Vec::new()
        } else {
            for other in &parsed.other {
                covers.add_whole(&other.path);
            }
            let changes = git::changed_files(&info.worktree, &base, &head)?;

            story::not_in_story(covers.uncovered(&changes))
        };

        let marks = lock(&self.store).story_marks(task)?;
        let dismissed = lock(&self.store).dismissed_findings(task)?;

        Ok(Some(StoryView {
            task,
            commit: stored.commit,
            head,
            fingerprint: stored.fingerprint,
            json: stored.json,
            posted_at: stored.posted_at,
            steps,
            not_in_story,
            findings,
            marks,
            dismissed,
        }))
    }

    /// When the Merged head moved but no step of the story is out of date and nothing is
    /// not in the story, keeps the story with its ranges moved to the head as the
    /// current one. Marks stay valid: ids and code are the same. False when the story
    /// needs a writer, or is gone or replaced meanwhile.
    pub fn keep_story_current(&self, task: TaskId) -> Result<bool, Error> {
        let Some(view) = self.story_view(task)? else {
            return Ok(false);
        };
        if view.steps.iter().any(|step| step.stale) || !view.not_in_story.is_empty() {
            return Ok(false);
        }

        let mut story: Story = serde_json::from_str(&view.json)
            .map_err(|error| Error::Invalid(format!("the stored story is invalid: {error}")))?;
        let (base, head) = self.merged_range(task)?;
        let worktree = self.task(task)?.worktree;

        let mut remap = story::Mapper::new(&worktree, &view.commit, &head);
        let steps = story.flows.iter_mut().flat_map(|flow| &mut flow.steps);
        for (step, found) in steps.zip(&view.steps) {
            for (code, block) in step.code.iter_mut().zip(&found.blocks) {
                code.lines = block.lines.map(|(first, last)| [first, last]);
            }
            for test in &mut step.tests {
                let length =
                    git::blob_shape(&worktree, &head, &test.path)?.map(|shape| shape.lines);
                let mapped = remap.map(&test.path, Some([test.line, test.line]), length)?;

                test.line = mapped.lines.map_or(test.line, |[first, _]| first);
            }
        }
        for (finding, found) in story.findings.iter_mut().zip(&view.findings) {
            finding.code.clone_from(&found.code);
        }

        let json = serde_json::to_string(&story)
            .map_err(|error| Error::Invalid(format!("cannot write the story: {error}")))?;
        let changes = git::changed_files(&worktree, &base, &head)?;
        let kept = story::parse(&json).is_ok_and(|story| {
            story::check(&story, &changes, &mut |path| {
                git::blob_shape(&worktree, &head, path)
            })
            .is_ok_and(|problems| problems.is_empty())
        });
        if !kept {
            return Ok(false);
        }

        let fingerprint = self
            .diff_at(task, ReviewSource::Merged, Some(&head))?
            .fingerprint;

        lock(&self.store).move_story(task, (&view.commit, &view.json), &head, fingerprint, &json)
    }

    /// Marks a finding of the task's story as not an issue, or clears the mark.
    pub fn set_finding_dismissed(
        &self,
        task: TaskId,
        finding: &str,
        dismissed: bool,
    ) -> Result<(), Error> {
        loop {
            let stored = lock(&self.store)
                .story(task)?
                .ok_or_else(|| Error::Invalid(format!("task {} has no review story", task.0)))?;
            let parsed: Story = serde_json::from_str(&stored.json)
                .map_err(|error| Error::Invalid(format!("the stored story is invalid: {error}")))?;

            if !parsed.findings.iter().any(|found| found.id == finding) {
                return Err(Error::Invalid(format!(
                    "the story has no finding \"{finding}\""
                )));
            }

            let store = lock(&self.store);
            let current = store.story(task)?;
            // A new story may have replaced the one that was parsed.
            if current.is_some_and(|current| {
                current.posted_at == stored.posted_at && current.json == stored.json
            }) {
                return store.set_finding_dismissed(task, finding, dismissed);
            }
        }
    }

    /// Marks the step of the task's story reviewed with this digest, or clears its mark.
    pub fn set_story_mark(
        &self,
        task: TaskId,
        step: &str,
        digest: u64,
        reviewed: bool,
    ) -> Result<(), Error> {
        lock(&self.store).set_story_mark(task, step, digest, reviewed)
    }

    /// The story of the task, as it was posted.
    pub fn story(&self, task: TaskId) -> Result<Option<StoredStory>, Error> {
        lock(&self.store).story(task)
    }

    /// The task, when the user approved the Merged changes as they are now.
    pub fn check_approved(&self, id: TaskId) -> Result<TaskInfo, Error> {
        let head = git::commit_of(&self.task(id)?.worktree, "HEAD")?;

        self.check_approved_at(id, &head)
    }

    /// The task, when the user approved the Merged changes as they are at `commit`.
    pub fn check_approved_at(&self, id: TaskId, commit: &str) -> Result<TaskInfo, Error> {
        let task = self.task(id)?;
        let Some(approved) = task.approved else {
            return Err(Error::Invalid(
                "the task is not approved: approve its changes in Review first".to_owned(),
            ));
        };

        let current = self.diff_at(id, ReviewSource::Merged, Some(commit))?;
        if task.approval_stale || current.fingerprint != approved {
            return Err(Error::Invalid(
                "the changes changed since you approved them: approve them again".to_owned(),
            ));
        }

        Ok(task)
    }

    /// The folder of the project's repository.
    pub fn project_path(&self, project: ProjectId) -> Result<PathBuf, Error> {
        lock(&self.store)
            .project(project)?
            .map(|stored| stored.path)
            .ok_or(Error::UnknownProject(project.0))
    }

    /// The plan the user wrote for the project and did not send yet.
    pub fn plan_draft(&self, project: ProjectId) -> Result<Option<String>, Error> {
        lock(&self.store).plan_draft(project)
    }

    /// Stores the project's plan draft; `None` clears it.
    pub fn set_plan_draft(&self, project: ProjectId, text: Option<&str>) -> Result<(), Error> {
        lock(&self.store).set_plan_draft(project, text)
    }

    /// `gh`, its sign-in and the `origin` remote of the project.
    pub fn github_status(
        &self,
        github: &Github,
        project: ProjectId,
    ) -> Result<GithubStatus, Error> {
        let root = self.project_path(project)?;

        Ok(github.status(&root))
    }

    /// The project's local branches, newest commit first.
    pub fn local_branches(&self, project: ProjectId) -> Result<Vec<String>, Error> {
        git::local_branches(&self.project_path(project)?)
    }

    /// The branches a new task can continue, and what the project folder looks like.
    pub fn task_branches(&self, project: ProjectId) -> Result<TaskBranchList, Error> {
        let root = self.project_path(project)?;

        let LoadedConfig { config, .. } = config::load(&root);
        let base_branch = git::default_base_branch(&root, config.worktrees.base_branch.as_deref());

        let tasks = self.open_tasks(project)?;
        let task_of = |branch: &str| {
            tasks
                .iter()
                .find(|task| {
                    task.branch == branch
                        || task
                            .agents
                            .iter()
                            .any(|agent| agent.role == AgentRole::Worker && agent.branch == branch)
                })
                .map(|task| task.id)
        };
        let checked_out = git::worktree_branches(&root)?;

        let local = git::local_branches(&root)?;
        let remote_only: Vec<String> = git::origin_branches(&root)?
            .into_iter()
            .filter(|branch| !local.contains(branch))
            .collect();

        let mut branches = Vec::new();
        for name in local.into_iter().filter(|branch| *branch != base_branch) {
            let checked_out = checked_out.get(&name).cloned();
            branches.push(ExistingBranch {
                task: task_of(&name),
                in_project_folder: checked_out
                    .as_deref()
                    .is_some_and(|path| same_path(path, &root)),
                checked_out,
                name,
                remote_only: false,
            });
        }
        for name in remote_only
            .into_iter()
            .filter(|branch| *branch != base_branch)
        {
            branches.push(ExistingBranch {
                task: task_of(&name),
                checked_out: None,
                in_project_folder: false,
                name,
                remote_only: true,
            });
        }

        Ok(TaskBranchList {
            branches,
            project_folder_changes: git::tracked_changes(&root)?,
            project_folder: root,
            base_branch,
        })
    }

    /// `owner/name` of the project's `origin`, when it is on github.com.
    pub fn repository(&self, project: ProjectId) -> Result<Option<String>, Error> {
        let root = self.project_path(project)?;

        Ok(git::origin_url(&root).and_then(|url| github::parse_repository(&url)))
    }

    /// `[checks]` of the project's config. A config with a problem is an error, so a
    /// broken file never counts as "no checks".
    pub fn checks_config(&self, project: ProjectId) -> Result<ChecksConfig, Error> {
        let LoadedConfig { config, error } = config::load(&self.project_path(project)?);
        if let Some(error) = error {
            return Err(Error::Invalid(format!(
                "the project config has a problem: {error}"
            )));
        }

        Ok(config.checks)
    }

    /// The project's config file as it is on disk now, and why it could not be read.
    /// A file with a problem gives the defaults.
    pub fn project_config(
        &self,
        project: ProjectId,
    ) -> Result<(ProjectConfigFields, Option<String>), Error> {
        Ok(config::read_fields(&self.project_path(project)?))
    }

    /// Writes the fields that differ from `base` into the project's config file.
    pub fn save_project_config(
        &self,
        project: ProjectId,
        base: &ProjectConfigFields,
        fields: &ProjectConfigFields,
    ) -> Result<(), Error> {
        config::save(&self.project_path(project)?, base, fields)
    }

    /// Records the pull request of the task.
    pub fn set_pull_request(
        &self,
        id: TaskId,
        link: &PrLink,
        close_after_merge: bool,
    ) -> Result<TaskInfo, Error> {
        lock(&self.store).set_pull_request(id, link, close_after_merge)?;

        self.task(id)
    }

    /// Records the commit last pushed to the task's pull request.
    pub fn set_pull_request_head(&self, id: TaskId, head: &str) -> Result<TaskInfo, Error> {
        self.task(id)?;
        lock(&self.store).set_pull_request_head(id, head)?;

        self.task(id)
    }

    /// How many commits the local branch has that `head` does not.
    pub fn commits_outside(
        &self,
        project: ProjectId,
        branch: &str,
        head: &str,
    ) -> Result<u32, Error> {
        let root = self.project_path(project)?;

        git::commits_not_in(&root, &format!("refs/heads/{branch}"), head)
    }

    pub fn set_close_after_merge(&self, id: TaskId, close: bool) -> Result<TaskInfo, Error> {
        self.task(id)?;
        lock(&self.store).set_close_after_merge(id, close)?;

        self.task(id)
    }

    /// Deletes a local branch whose commits are all in a merged pull request. A squash
    /// merge leaves the branch looking unmerged, so closing a task keeps it. The caller
    /// checked that no commit is lost. Missing branches are fine. The branch of a task
    /// that continued an existing branch is never deleted.
    pub fn delete_merged_branch(&self, task: &TaskInfo, branch: &str) -> Result<(), Error> {
        if task.branch_source == BranchSource::Existing {
            return Err(Error::Invalid(format!(
                "the branch {branch:?} existed before the task, so it stays"
            )));
        }

        let root = self.project_path(task.project)?;

        if git::branch_exists(&root, branch)? {
            git::branch_delete(&root, branch)?;
        }

        Ok(())
    }

    /// What closing the task would throw away.
    pub fn close_check(&self, id: TaskId) -> Result<CloseCheck, Error> {
        let task = self.task(id)?;

        let mut check = CloseCheck::default();
        let mut worktrees = Vec::new();
        if task.worktree.is_dir() {
            worktrees.push(task.worktree.clone());
        }

        for agent in &task.agents {
            if matches!(
                agent.lifecycle,
                AgentLifecycle::Starting | AgentLifecycle::Running
            ) {
                check.running_agents += 1;
            }

            let own = agent.role == AgentRole::Worker && agent.worktree != task.worktree;
            if !own {
                continue;
            }
            if agent.worktree.is_dir() && !worktrees.contains(&agent.worktree) {
                worktrees.push(agent.worktree.clone());
            }
            if task.worktree.is_dir() && !merged(&task, &agent.branch)? {
                check.unmerged_workers.push(agent.name.clone());
            }
        }

        for worktree in worktrees {
            check.uncommitted_files = check
                .uncommitted_files
                .saturating_add(git::uncommitted_files(&worktree)?);
        }

        if let Some(root) = self.project_root(task.project) {
            check.merged_branches = merged_branches(&root, &task)?;
        }

        Ok(check)
    }

    /// Runs the teardown script, removes the task worktree and the workers' own
    /// worktrees (uncommitted changes go with them), deletes the branches merged into
    /// the base branch and marks the task closed. The caller stopped the task's processes first. A failure leaves the
    /// task marked as closing, so a retry or the next daemon start finishes it.
    pub fn close_task(&self, id: TaskId) -> Result<ClosedTask, Error> {
        self.close_task_reporting(id, &mut |_| {})
    }

    /// Like [`Self::close_task`], and calls `report` as each step starts.
    pub fn close_task_reporting(
        &self,
        id: TaskId,
        report: &mut dyn FnMut(CloseStep),
    ) -> Result<ClosedTask, Error> {
        self.finish_close(id, true, report)
    }

    /// Finishes every close that did not end, for example after a crash. No teardown
    /// script runs, because the task's processes are gone.
    pub fn recover_closing(&self) {
        let tasks = match lock(&self.store).closing_tasks() {
            Ok(tasks) => tasks,
            Err(error) => {
                log::error!("cannot list the tasks that were closing: {error}");

                return;
            }
        };

        for task in tasks {
            match self.finish_close(task, false, &mut |_| {}) {
                Ok(_) => log::info!("finished closing task {}", task.0),
                Err(error) => log::error!("cannot finish closing task {}: {error}", task.0),
            }
        }
    }

    fn finish_close(
        &self,
        id: TaskId,
        teardown: bool,
        report: &mut dyn FnMut(CloseStep),
    ) -> Result<ClosedTask, Error> {
        let (task, root) = {
            let store = lock(&self.store);
            let task = store
                .task_including_closed(id)?
                .ok_or_else(|| Error::Invalid(format!("no task with id {}", id.0)))?;
            if task.closed {
                return Err(Error::Invalid(format!("task {} is closed already", id.0)));
            }
            let root = store
                .project(task.project)?
                .ok_or(Error::UnknownProject(task.project.0))?
                .path;

            (task, root)
        };

        lock(&self.store).begin_closing(id)?;
        report(CloseStep::RemovingWorktrees);

        let LoadedConfig { config, .. } = config::load(&root);
        if teardown
            && task.worktree.is_dir()
            && !config.worktrees.teardown.trim().is_empty()
            && let Err(error) = run_teardown(&config.worktrees.teardown, &task)
        {
            log::error!("the teardown of task {} failed: {error}", id.0);
        }

        let _creating = lock(&self.creating);

        let own = task
            .agents
            .iter()
            .filter(|agent| agent.role == AgentRole::Worker && agent.worktree != task.worktree)
            .map(|agent| agent.worktree.as_path());
        for worktree in own.chain([task.worktree.as_path()]) {
            if worktree.symlink_metadata().is_ok() {
                git::worktree_remove(&root, worktree)?;
            }
        }
        if let Err(error) = git::worktree_prune(&root) {
            log::warn!("cannot prune the worktrees of {}: {error}", root.display());
        }

        // Checked again now: a branch merged since the check loses nothing either.
        match merged_branches(&root, &task) {
            Ok(branches) => {
                if !branches.is_empty() {
                    report(CloseStep::DeletingBranch);
                }

                for branch in branches {
                    if let Err(error) = git::branch_delete(&root, &branch) {
                        log::warn!("cannot delete the merged branch {branch}: {error}");
                    }
                }
            }
            Err(error) => log::warn!("cannot find the merged branches of {}: {error}", id.0),
        }

        let stopped = lock(&self.store).close_task(id)?;
        let mut task = lock(&self.store)
            .task_including_closed(id)?
            .ok_or_else(|| Error::Invalid(format!("no task with id {}", id.0)))?;
        self.fill_pr_base(&mut task);

        Ok(ClosedTask { task, stopped })
    }

    /// Ports no task of any project uses, so two projects never share a port.
    fn reserve_ports(&self, config: &ProjectConfig) -> Result<Vec<u16>, Error> {
        let Some(range) = &config.worktrees.ports else {
            return Ok(Vec::new());
        };

        let used = lock(&self.store).all_task_ports()?;

        task::allocate_ports(range, &used)
    }

    /// The steps after the worktree exists; any failure here is rolled back.
    #[expect(
        clippy::too_many_arguments,
        reason = "each value is a different part of one task"
    )]
    fn record(
        &self,
        root: &Path,
        config: &ProjectConfig,
        request: &CreateTask,
        names: &TaskNames<'_>,
        worktree: &Path,
        ports: &[u16],
        created_by: Option<AgentId>,
    ) -> Result<TaskInfo, Error> {
        task::copy_files(root, worktree, &config.worktrees.copy)?;

        lock(&self.store).add_task_by(
            &NewTask {
                project: request.project,
                name: names.name,
                branch: names.branch,
                base: names.base,
                pr_base: names.pr_base,
                worktree,
                ports,
                branch_source: names.branch_source,
            },
            created_by,
        )
    }

    fn info(&self, project: StoredProject) -> Result<ProjectInfo, Error> {
        let LoadedConfig { config, error } = config::load(&project.path);
        let base_branch =
            git::default_base_branch(&project.path, config.worktrees.base_branch.as_deref());
        let mut tasks = lock(&self.store).list_tasks(project.id)?;
        for task in &mut tasks {
            if task.pr_base.is_empty() {
                task.pr_base.clone_from(&base_branch);
            }
        }

        let (start, grill) = {
            let store = lock(&self.store);

            (
                store.start_agent(project.id)?,
                store.project_agent(project.id, AgentRole::Grill)?,
            )
        };

        Ok(ProjectInfo {
            id: project.id,
            name: project.name,
            path: project.path,
            base_branch,
            config_error: error,
            tasks,
            start,
            grill,
        })
    }
}

/// The names a task is recorded with.
struct TaskNames<'a> {
    name: &'a str,
    branch: &'a str,
    base: &'a str,
    pr_base: &'a str,
    branch_source: BranchSource,
}

/// How a task gets its branch.
enum BranchOrigin {
    /// A new branch cut from this start point.
    New { from: String },
    /// A local branch that already exists.
    Local,
    /// A branch only on `origin`; the task gets a local branch that tracks it.
    Remote,
}

/// Everything decided about a new task before anything is made on disk.
struct TaskPlan {
    name: String,
    branch: String,
    base: String,
    pr_base: String,
    worktree: PathBuf,
    branch_source: BranchSource,
    origin: BranchOrigin,
    /// The project folder has the task branch checked out; it moves to this branch first.
    switch_project_folder_to: Option<String>,
}

/// The branch the project's pull requests merge into: the configured one, else the one
/// `origin/HEAD` points at, else the current branch.
fn project_base_branch(root: &Path) -> String {
    let LoadedConfig { config, .. } = config::load(root);

    git::default_base_branch(root, config.worktrees.base_branch.as_deref())
}

/// One worktree of a task diff and who owns its files.
struct Section {
    worktree: PathBuf,
    base: String,
    /// The worker that owns the worktree; `None` for the task worktree.
    owner: Option<AgentId>,
}

impl Section {
    /// The worktree of a worker is read at its `HEAD`, the task worktree at `head`.
    fn tip<'a>(&self, head: &'a str) -> &'a str {
        if self.owner.is_some() { "HEAD" } else { head }
    }
}

/// What a diff of a task reads.
struct DiffPlan {
    agents: Vec<AgentInfo>,
    /// The commit `Merged` reads, and the tip of the task worktree.
    head: String,
    sections: Vec<Section>,
}

fn scope_of(source: ReviewSource) -> git::DiffScope {
    match source {
        ReviewSource::Live => git::DiffScope::WorkingTree,
        ReviewSource::Merged => git::DiffScope::Committed,
    }
}

/// Who changed the files of one section.
struct Authors<'a> {
    owner: Option<AgentId>,
    /// The agent of the newest commit of each path.
    trailers: HashMap<Vec<u8>, String>,
    uncommitted: HashSet<Vec<u8>>,
    names: &'a HashMap<&'a str, Option<AgentId>>,
}

impl Authors<'_> {
    fn of(&self, raw_path: &[u8]) -> Option<AgentId> {
        // Uncommitted work has no trailer, so it belongs to nobody.
        self.owner.or_else(|| {
            if self.uncommitted.contains(raw_path) {
                return None;
            }

            self.trailers
                .get(raw_path)
                .and_then(|name| self.names.get(name.as_str()).copied().flatten())
        })
    }
}

fn authors<'a>(
    section: &Section,
    head: &str,
    source: ReviewSource,
    names: &'a HashMap<&'a str, Option<AgentId>>,
) -> Result<Authors<'a>, Error> {
    let (trailers, uncommitted) = match section.owner {
        Some(_) => (HashMap::new(), HashSet::new()),
        None => (
            git::attribution_at(&section.worktree, &section.base, head)?,
            match source {
                ReviewSource::Live => git::uncommitted_paths(&section.worktree)?,
                ReviewSource::Merged => HashSet::new(),
            },
        ),
    };

    Ok(Authors {
        owner: section.owner,
        trailers,
        uncommitted,
        names,
    })
}

/// The section of a worker with its own worktree, unless the task branch has all of its
/// work already.
fn unmerged_section(task: &TaskInfo, worker: &AgentInfo) -> Result<Option<Section>, Error> {
    let worker_head = git::commit_of(&worker.worktree, "HEAD")?;
    let task_head = git::commit_of(&task.worktree, "HEAD")?;
    if git::is_ancestor(&task.worktree, &worker_head, &task_head)?
        && git::uncommitted_files(&worker.worktree)? == 0
    {
        return Ok(None);
    }

    // Not the recorded start commit: what the task branch took already must not show twice.
    let base = git::merge_base(&worker.worktree, &task_head)?;

    Ok(Some(Section {
        worktree: worker.worktree.clone(),
        base,
        owner: Some(worker.id),
    }))
}

/// The task branch has every commit of `branch`.
fn merged(task: &TaskInfo, branch: &str) -> Result<bool, Error> {
    git::is_ancestor(&task.worktree, branch, "HEAD")
}

/// Agent names that belong to one agent of the task. A name two agents share (a worker
/// called "orchestrator") names nobody, because a trailer cannot tell them apart.
fn unique_names(agents: &[AgentInfo]) -> HashMap<&str, Option<AgentId>> {
    let mut names: HashMap<&str, Option<AgentId>> = HashMap::new();

    for agent in agents {
        names
            .entry(agent.name.as_str())
            .and_modify(|owner| *owner = None)
            .or_insert(Some(agent.id));
    }

    names
}

/// Runs the script with `sh -c` in the task worktree, with the setup script's
/// environment. Kills it after [`TEARDOWN_TIMEOUT`].
/// The task branch and workers' own branches whose tip is in the base branch, so
/// deleting them loses no commit.
fn merged_branches(root: &Path, task: &TaskInfo) -> Result<Vec<String>, Error> {
    let base = format!("refs/heads/{}", task.base);
    if !git::branch_exists(root, &task.base)? {
        return Ok(Vec::new());
    }

    let own = task
        .agents
        .iter()
        .filter(|agent| agent.role == AgentRole::Worker && agent.worktree != task.worktree)
        .map(|agent| agent.branch.as_str());

    let mut merged = Vec::new();
    let task_branch =
        (task.branch_source != BranchSource::Existing).then_some(task.branch.as_str());
    for branch in task_branch.into_iter().chain(own) {
        if merged.iter().any(|known| known == branch) || !git::branch_exists(root, branch)? {
            continue;
        }
        if git::is_ancestor(root, &format!("refs/heads/{branch}"), &base)? {
            merged.push(branch.to_owned());
        }
    }

    Ok(merged)
}

fn run_teardown(script: &str, task: &TaskInfo) -> Result<(), Error> {
    let io_error = |action: &str| {
        let action = action.to_owned();
        move |source| Error::Io { action, source }
    };

    let mut child = Command::new("sh")
        .arg("-c")
        .arg(script)
        .current_dir(&task.worktree)
        .envs(task_env(task))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(io_error("start the teardown script"))?;

    let deadline = Instant::now() + TEARDOWN_TIMEOUT;
    loop {
        if let Some(status) = child
            .try_wait()
            .map_err(io_error("wait for the teardown"))?
        {
            return if status.success() {
                Ok(())
            } else {
                Err(Error::Invalid(format!("the script ended with {status}")))
            };
        }

        if Instant::now() >= deadline {
            if let Ok(group) = libc::pid_t::try_from(child.id()) {
                // SAFETY: killpg takes plain integers and has no memory effects.
                unsafe {
                    libc::killpg(group, libc::SIGKILL);
                }
            }
            child.wait().map_err(io_error("wait for the teardown"))?;

            return Err(Error::Invalid(format!(
                "the script ran longer than {} seconds",
                TEARDOWN_TIMEOUT.as_secs()
            )));
        }

        std::thread::park_timeout(Duration::from_millis(50));
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn check_derived_branch(root: &Path, prefix: &str, branch: &str) -> Result<(), Error> {
    git::check_branch_name(root, branch).map_err(|error| match error {
        Error::Invalid(_) => Error::Invalid(format!(
            "the branch prefix {prefix:?} (Settings › General) makes {branch:?}, which is not a valid branch name"
        )),
        other => other,
    })
}

fn remove_task_leftovers(root: &Path, branch: &str, worktree: &Path, delete_branch: bool) {
    if let Err(error) = git::worktree_remove(root, worktree) {
        log::error!("cannot remove the worktree {}: {error}", worktree.display());
    }
    if delete_branch && let Err(error) = git::branch_delete(root, branch) {
        log::error!("cannot delete the branch {branch}: {error}");
    }
}

/// True when both paths name the same folder. Falls back to the paths as given when one
/// cannot be resolved.
fn same_path(first: &Path, second: &Path) -> bool {
    let resolve = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());

    resolve(first) == resolve(second)
}

/// `SWARM_TASK`, `SWARM_PORT` and `SWARM_PORTS` of a task: the environment of its setup
/// script and of its local checks.
pub fn task_env(task: &TaskInfo) -> Vec<(String, String)> {
    ports_env(task.id, &task.ports)
}

fn ports_env(task: TaskId, ports: &[u16]) -> Vec<(String, String)> {
    let mut env = vec![("SWARM_TASK".to_owned(), task.0.to_string())];

    if let Some(first) = ports.first() {
        let list: Vec<String> = ports.iter().map(u16::to_string).collect();

        env.push(("SWARM_PORT".to_owned(), first.to_string()));
        env.push(("SWARM_PORTS".to_owned(), list.join(",")));
    }

    env
}
