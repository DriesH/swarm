//! Runs the `git` binary. User text only ever travels as an argument, never through a shell.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io::{Read as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use swarm_protocol::{
    DIFF_FILES, DIFF_LINE_BYTES, DIFF_LINES, DIFF_LINES_PER_FILE, DiffHunk, DiffLine, DiffLineKind,
    DiffStat, FILES_LISTED, FOLD_LINES, FileChange, FileDiff, FileStat, Fold,
};

use crate::Error;
use crate::process;

mod folds;

/// Apps started from Finder get a minimal `PATH`, so known install folders come second.
const FALLBACK_BINARIES: [&str; 3] = [
    "/usr/bin/git",
    "/opt/homebrew/bin/git",
    "/usr/local/bin/git",
];

const FALLBACK_BASE_BRANCH: &str = "main";

fn binary() -> Result<&'static Path, Error> {
    static BINARY: OnceLock<Option<PathBuf>> = OnceLock::new();

    BINARY
        .get_or_init(find_binary)
        .as_deref()
        .ok_or(Error::GitMissing)
}

fn find_binary() -> Option<PathBuf> {
    let on_path = std::env::var_os("PATH").into_iter().flat_map(|paths| {
        std::env::split_paths(&paths)
            .map(|folder| folder.join("git"))
            .collect::<Vec<_>>()
    });
    let known = FALLBACK_BINARIES.iter().map(PathBuf::from);

    on_path.chain(known).find(|candidate| candidate.is_file())
}

struct Output {
    success: bool,
    code: Option<i32>,
    stdout: String,
    /// Untouched, for NUL-separated output.
    raw: Vec<u8>,
    stderr: String,
}

fn execute<I, S>(directory: &Path, arguments: I) -> Result<(Vec<OsString>, Output), Error>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    execute_with(directory, arguments, &[])
}

fn execute_with<I, S>(
    directory: &Path,
    arguments: I,
    environment: &[(&str, &str)],
) -> Result<(Vec<OsString>, Output), Error>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let arguments: Vec<OsString> = arguments
        .into_iter()
        .map(|argument| argument.as_ref().to_owned())
        .collect();

    let output = git_command(directory, &arguments, environment)?
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|source| Error::Io {
            action: "run git".to_owned(),
            source,
        })?;

    Ok((arguments, captured(output)))
}

/// Like [`execute`], with `input` on stdin. A thread feeds git, so a long input and a long
/// output cannot block each other.
fn execute_fed<I, S>(
    directory: &Path,
    arguments: I,
    input: Vec<u8>,
) -> Result<(Vec<OsString>, Output), Error>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let arguments: Vec<OsString> = arguments
        .into_iter()
        .map(|argument| argument.as_ref().to_owned())
        .collect();
    let io_error = |source| Error::Io {
        action: "run git".to_owned(),
        source,
    };

    let mut child = git_command(directory, &arguments, &[])?
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(io_error)?;

    let feeder = child.stdin.take().map(|mut pipe| {
        std::thread::spawn(move || {
            // Git may stop reading early, on a bad option for example.
            if let Err(error) = pipe.write_all(&input) {
                log::debug!("git stopped reading its input: {error}");
            }
        })
    });
    let output = child.wait_with_output().map_err(io_error)?;

    if let Some(feeder) = feeder
        && feeder.join().is_err()
    {
        log::warn!("the thread feeding git panicked");
    }

    Ok((arguments, captured(output)))
}

fn git_command(
    directory: &Path,
    arguments: &[OsString],
    environment: &[(&str, &str)],
) -> Result<Command, Error> {
    let mut command = Command::new(binary()?);
    command
        .arg("-C")
        .arg(directory)
        .args(arguments)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .envs(environment.iter().copied());

    Ok(command)
}

fn captured(output: std::process::Output) -> Output {
    Output {
        success: output.status.success(),
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).trim().to_owned(),
        raw: output.stdout,
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
    }
}

fn failure(arguments: &[OsString], output: &Output) -> Error {
    let command = arguments
        .iter()
        .map(|argument| argument.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ");

    Error::Git {
        command,
        stderr: output.stderr.clone(),
    }
}

/// Runs git in `directory` and returns trimmed stdout.
fn run<I, S>(directory: &Path, arguments: I) -> Result<String, Error>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let (arguments, output) = execute(directory, arguments)?;

    if !output.success {
        return Err(failure(&arguments, &output));
    }

    Ok(output.stdout)
}

/// Larger untracked files count as one file with no lines.
const MAX_COUNTED_BYTES: u64 = 1 << 20;

/// Git treats a file as binary when a NUL shows up in its first 8000 bytes.
const BINARY_SNIFF: usize = 8000;

/// Untracked files past this many get no line count.
const MAX_COUNTED_FILES: usize = 2000;

/// Untracked files past this many are not looked at.
const MAX_UNTRACKED_FILES: usize = 10_000;

/// Bytes read from untracked files per call; later files get no line count.
const MAX_TOTAL_BYTES: u64 = 32 << 20;

/// The commit `revision` points at.
pub fn commit_of(root: &Path, revision: &str) -> Result<String, Error> {
    let target = format!("{revision}^{{commit}}");

    run(root, ["rev-parse", "--verify", "--end-of-options", &target])
}

/// The commit where `HEAD` and `revision` split.
pub fn merge_base(worktree: &Path, revision: &str) -> Result<String, Error> {
    merge_base_at(worktree, "HEAD", revision)
}

/// The commit where `tip` and `revision` split.
pub fn merge_base_at(worktree: &Path, tip: &str, revision: &str) -> Result<String, Error> {
    run(worktree, ["merge-base", "--end-of-options", tip, revision])
}

/// The commit at `HEAD` of `worktree`, read together with the branch `HEAD` points at,
/// which must be `branch`. A detached `HEAD` or another branch is an error.
pub fn branch_head(worktree: &Path, branch: &str) -> Result<String, Error> {
    let printed = run(
        worktree,
        ["rev-parse", "HEAD", "--symbolic-full-name", "HEAD"],
    )?;
    let mut lines = printed.lines();
    let (Some(commit), Some(reference)) = (lines.next(), lines.next()) else {
        return Err(Error::Invalid(
            "git did not print the commit at HEAD".to_owned(),
        ));
    };

    if reference != format!("refs/heads/{branch}") {
        return Err(Error::Invalid(format!(
            "the task worktree is not on the task branch `{branch}`: check it out first"
        )));
    }

    Ok(commit.to_owned())
}

/// What the working tree of `worktree` changed since `base`: committed and uncommitted
/// work, plus untracked files. A binary or huge untracked file counts as a file with no
/// lines.
pub fn diff_stat(worktree: &Path, base: &str) -> Result<DiffStat, Error> {
    diff_files(worktree, base).map(|(stat, _)| stat)
}

/// The totals of [`diff_stat`] and the changed files, most changed lines first. The list
/// stops at [`FILES_LISTED`] files; the totals count all of them.
pub fn diff_files(worktree: &Path, base: &str) -> Result<(DiffStat, Vec<FileStat>), Error> {
    // `diff-index` never writes the index, so it cannot block the agent's own git.
    let (arguments, output) = execute(
        worktree,
        [
            "diff-index",
            "--numstat",
            "-z",
            "--no-renames",
            "--end-of-options",
            base,
            "--",
        ],
    )?;
    if !output.success {
        return Err(failure(&arguments, &output));
    }

    // Keyed by the raw bytes, so names that are not UTF-8 never collide.
    let mut files: HashMap<Vec<u8>, (u32, u32)> = HashMap::new();
    let (mut additions, mut deletions) = (0_u32, 0_u32);

    add_numstat(&output.raw, &mut files, &mut additions, &mut deletions);

    let (arguments, output) = execute(
        worktree,
        ["ls-files", "--others", "--exclude-standard", "-z"],
    )?;
    if !output.success {
        return Err(failure(&arguments, &output));
    }

    let mut budget = MAX_TOTAL_BYTES;
    for (index, path) in output
        .raw
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .take(MAX_UNTRACKED_FILES)
        .enumerate()
    {
        let mut lines = 0;
        if index < MAX_COUNTED_FILES {
            lines = count_lines(&worktree.join(OsStr::from_bytes(path)), &mut budget);
        }

        additions = additions.saturating_add(lines);

        // A path deleted from the index but still on disk is in both lists.
        let entry = files.entry(path.to_vec()).or_default();
        entry.0 = entry.0.saturating_add(lines);
    }

    let stat = DiffStat {
        files: u32::try_from(files.len()).unwrap_or(u32::MAX),
        additions,
        deletions,
    };

    Ok((stat, listed_files(files)))
}

/// A numstat count; binary files print `-`.
fn parse_count(count: &[u8]) -> u32 {
    std::str::from_utf8(count)
        .ok()
        .and_then(|count| count.parse().ok())
        .unwrap_or(0)
}

/// Most changed lines first, ties by path so the order is stable. A name that is not
/// UTF-8 is listed with replacement characters, because the wire format needs UTF-8.
fn listed_files(files: HashMap<Vec<u8>, (u32, u32)>) -> Vec<FileStat> {
    let mut sorted: Vec<(Vec<u8>, (u32, u32))> = files.into_iter().collect();

    sorted.sort_by(|(one_path, one), (other_path, other)| {
        let changed = |(added, removed): &(u32, u32)| u64::from(*added) + u64::from(*removed);

        changed(other)
            .cmp(&changed(one))
            .then_with(|| one_path.cmp(other_path))
    });
    sorted.truncate(FILES_LISTED);

    sorted
        .into_iter()
        .map(|(path, (additions, deletions))| FileStat {
            path: PathBuf::from(String::from_utf8_lossy(&path).into_owned()),
            additions,
            deletions,
        })
        .collect()
}

/// Adds the entries of `numstat -z` output to the totals and to each file. A file can
/// appear once per commit, so its counts add up.
fn add_numstat(
    raw: &[u8],
    files: &mut HashMap<Vec<u8>, (u32, u32)>,
    additions: &mut u32,
    deletions: &mut u32,
) {
    for entry in raw
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        let mut parts = entry.splitn(3, |byte| *byte == b'\t');
        let (Some(added), Some(removed), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };

        let (added, removed) = (parse_count(added), parse_count(removed));

        *additions = additions.saturating_add(added);
        *deletions = deletions.saturating_add(removed);

        let file = files.entry(path.to_vec()).or_default();
        file.0 = file.0.saturating_add(added);
        file.1 = file.1.saturating_add(removed);
    }
}

/// What the commits since `base` that carry `Swarm-Agent: <agent>` changed. Work that
/// is not committed yet, and commits of other agents, do not count.
pub fn trailer_stat(
    worktree: &Path,
    base: &str,
    agent: &str,
) -> Result<(DiffStat, Vec<FileStat>), Error> {
    let pattern = format!("--grep=^Swarm-Agent: {}$", regex_escape(agent));
    let range = format!("{base}..HEAD");

    let (arguments, output) = execute(
        worktree,
        [
            "log",
            "--numstat",
            "-z",
            "--format=",
            "--no-renames",
            &pattern,
            "--end-of-options",
            &range,
        ],
    )?;
    if !output.success {
        return Err(failure(&arguments, &output));
    }

    let mut files: HashMap<Vec<u8>, (u32, u32)> = HashMap::new();
    let (mut additions, mut deletions) = (0_u32, 0_u32);
    add_numstat(&output.raw, &mut files, &mut additions, &mut deletions);

    let stat = DiffStat {
        files: u32::try_from(files.len()).unwrap_or(u32::MAX),
        additions,
        deletions,
    };

    Ok((stat, listed_files(files)))
}

fn regex_escape(text: &str) -> String {
    let mut escaped = String::new();

    for character in text.chars() {
        if "\\.[]*^$".contains(character) {
            escaped.push('\\');
        }
        escaped.push(character);
    }

    escaped
}

/// Lines in a text file. A symlink is one line, like git sees it. Anything that is not a
/// regular file, or is binary, huge, unreadable or past the byte `budget`, has none.
fn count_lines(path: &Path, budget: &mut u64) -> u32 {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.file_type().is_symlink() {
        return 1;
    }
    if !meta.is_file() || meta.len() > MAX_COUNTED_BYTES || *budget == 0 {
        return 0;
    }

    let Some(file) = open_regular(path) else {
        return 0;
    };

    // The file may grow after the check above.
    let mut bytes = Vec::new();
    if file
        .take(MAX_COUNTED_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return 0;
    }

    *budget = budget.saturating_sub(bytes.len() as u64);
    if bytes.len() as u64 > MAX_COUNTED_BYTES {
        return 0;
    }
    if bytes[..bytes.len().min(BINARY_SNIFF)].contains(&0) {
        return 0;
    }

    let newlines = bytes.split(|byte| *byte == b'\n').count() - 1;
    let unterminated = bytes.last().is_some_and(|byte| *byte != b'\n');

    u32::try_from(newlines + usize::from(unterminated)).unwrap_or(u32::MAX)
}

/// The top folder of the repository that contains `path`.
pub fn repository_root(path: &Path) -> Result<PathBuf, Error> {
    let root = run(path, ["rev-parse", "--show-toplevel"])?;

    Ok(PathBuf::from(root))
}

/// The configured branch, else the branch `origin/HEAD` points at, else the current
/// branch, else `main`. A blank configured branch counts as none.
pub fn default_base_branch(root: &Path, configured: Option<&str>) -> String {
    if let Some(branch) = configured.filter(|branch| !branch.trim().is_empty()) {
        return branch.to_owned();
    }

    let remote = run(
        root,
        ["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    )
    .ok()
    .and_then(|reference| reference.strip_prefix("origin/").map(str::to_owned))
    .filter(|branch| !branch.is_empty());
    if let Some(branch) = remote {
        return branch;
    }

    run(root, ["branch", "--show-current"])
        .ok()
        .filter(|branch| !branch.is_empty())
        .unwrap_or_else(|| FALLBACK_BASE_BRANCH.to_owned())
}

pub fn branch_exists(root: &Path, branch: &str) -> Result<bool, Error> {
    let reference = format!("refs/heads/{branch}");
    let (arguments, output) = execute(root, ["show-ref", "--verify", "--quiet", &reference])?;

    match (output.success, output.code) {
        (true, _) => Ok(true),
        (false, Some(1)) => Ok(false),
        (false, _) => Err(failure(&arguments, &output)),
    }
}

/// Refuses a `base` that git would read as an option, or that is not a commit.
pub fn verify_start_point(root: &Path, base: &str) -> Result<(), Error> {
    if base.starts_with('-') {
        return Err(Error::Invalid(format!(
            "the start point {base:?} must not start with \"-\""
        )));
    }

    let revision = format!("{base}^{{commit}}");
    let (_, output) = execute(
        root,
        [
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &revision,
        ],
    )?;

    if !output.success {
        return Err(Error::Invalid(format!(
            "{base:?} is not a branch or a commit in this project"
        )));
    }

    Ok(())
}

/// Makes `branch` from `from` and checks it out in a new worktree at `path`.
pub fn worktree_add(root: &Path, branch: &str, path: &Path, from: &str) -> Result<(), Error> {
    let arguments = [
        OsStr::new("worktree"),
        OsStr::new("add"),
        OsStr::new("-b"),
        OsStr::new(branch),
        OsStr::new("--end-of-options"),
        path.as_os_str(),
        OsStr::new(from),
    ];
    run(root, arguments)?;

    Ok(())
}

pub fn worktree_remove(root: &Path, path: &Path) -> Result<(), Error> {
    let arguments = [
        OsStr::new("worktree"),
        OsStr::new("remove"),
        OsStr::new("--force"),
        OsStr::new("--end-of-options"),
        path.as_os_str(),
    ];
    run(root, arguments)?;

    Ok(())
}

/// The git folders a commit in a linked `worktree` writes: the shared objects, refs and
/// reflogs, and the worktree's own folder. Not the shared folder itself: hooks and the
/// config in it would run outside the sandbox. Empty for a main worktree.
pub fn writable_git_dirs(worktree: &Path) -> Result<Vec<PathBuf>, Error> {
    let shared = run(
        worktree,
        ["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let own = run(
        worktree,
        ["rev-parse", "--path-format=absolute", "--git-dir"],
    )?;
    if own == shared {
        return Ok(Vec::new());
    }

    let shared = PathBuf::from(shared);
    let mut folders: Vec<PathBuf> = ["objects", "refs", "logs"]
        .iter()
        .map(|folder| shared.join(folder))
        .filter(|folder| folder.is_dir())
        .collect();
    folders.push(PathBuf::from(own));

    Ok(folders)
}

/// How a merge ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeOutcome {
    /// False when git stopped on conflicts and left the merge for the caller.
    pub merged: bool,
    pub conflicts: Vec<PathBuf>,
    /// What git printed.
    pub output: String,
}

/// Merges `branch` into the branch checked out in `worktree`, always with a merge commit.
/// A conflict is an outcome; any other git failure is an error.
pub fn merge_branch(worktree: &Path, branch: &str) -> Result<MergeOutcome, Error> {
    let (arguments, output) = execute(
        worktree,
        ["merge", "--no-ff", "--no-edit", "--end-of-options", branch],
    )?;
    let printed = [output.stdout.as_str(), output.stderr.as_str()]
        .iter()
        .filter(|part| !part.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("\n");

    if output.success {
        return Ok(MergeOutcome {
            merged: true,
            conflicts: Vec::new(),
            output: printed,
        });
    }

    let conflicts: Vec<PathBuf> = run(worktree, ["diff", "--name-only", "--diff-filter=U"])?
        .lines()
        .map(PathBuf::from)
        .collect();
    if conflicts.is_empty() {
        let command = arguments
            .iter()
            .map(|argument| argument.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");

        return Err(Error::Invalid(format!("git {command} failed: {printed}")));
    }

    Ok(MergeOutcome {
        merged: false,
        conflicts,
        output: printed,
    })
}

/// One commit at a time per worktree, so two agents never race on `index.lock`.
fn commit_lock(worktree: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();

    let mut locks = LOCKS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner);

    Arc::clone(locks.entry(worktree.to_path_buf()).or_default())
}

/// Checks that every path is a plain relative path inside `worktree` and not in `.git`.
fn check_commit_paths(worktree: &Path, paths: &[PathBuf]) -> Result<(), Error> {
    if paths.is_empty() {
        return Err(Error::Invalid(
            "name the files to commit; committing everything is not allowed".to_owned(),
        ));
    }

    let real_worktree = worktree.canonicalize().map_err(|source| Error::Io {
        action: format!("read the worktree {}", worktree.display()),
        source,
    })?;

    for path in paths {
        let shown = path.display();

        if path.as_os_str().is_empty() || path.is_absolute() {
            return Err(Error::Invalid(format!(
                "{shown:?} must be a path relative to your worktree"
            )));
        }

        for component in path.components() {
            match component {
                Component::Normal(name) if name.eq_ignore_ascii_case(".git") => {
                    return Err(Error::Invalid(format!("{shown:?} is inside .git")));
                }
                Component::Normal(_) | Component::CurDir => {}
                _ => {
                    return Err(Error::Invalid(format!(
                        "{shown:?} must stay inside your worktree (no \"..\")"
                    )));
                }
            }
        }

        let parent = worktree.join(path.parent().unwrap_or(Path::new("")));
        if let Ok(real_parent) = parent.canonicalize()
            && !real_parent.starts_with(&real_worktree)
        {
            return Err(Error::Invalid(format!(
                "{shown:?} leads outside your worktree"
            )));
        }
    }

    Ok(())
}

/// Commits `paths` and nothing else in `worktree`. The author is `<agent> (Swarm)`, and
/// a `Swarm-Agent` trailer names the agent. Returns the new commit.
pub fn commit_paths(
    worktree: &Path,
    agent: &str,
    message: &str,
    paths: &[PathBuf],
) -> Result<String, Error> {
    if message.trim().is_empty() {
        return Err(Error::Invalid("the commit message is empty".to_owned()));
    }
    check_commit_paths(worktree, paths)?;

    let key = worktree.canonicalize().map_err(|source| Error::Io {
        action: format!("read the worktree {}", worktree.display()),
        source,
    })?;
    let lock = commit_lock(&key);
    let _held = lock.lock().unwrap_or_else(PoisonError::into_inner);

    let author = format!("{agent} (Swarm)");
    let email = run(worktree, ["config", "user.email"])
        .ok()
        .filter(|email| !email.is_empty());
    let mut environment = vec![
        ("GIT_LITERAL_PATHSPECS", "1"),
        ("GIT_AUTHOR_NAME", author.as_str()),
    ];
    if let Some(email) = &email {
        environment.push(("GIT_AUTHOR_EMAIL", email.as_str()));
    }

    let mut add: Vec<&OsStr> = vec![OsStr::new("add"), OsStr::new("--end-of-options")];
    add.extend(paths.iter().map(|path| path.as_os_str()));
    git_step(worktree, &add, &environment)?;

    let trailer = format!("Swarm-Agent: {agent}");
    let mut commit: Vec<&OsStr> = vec![
        OsStr::new("commit"),
        OsStr::new("-m"),
        OsStr::new(message),
        OsStr::new("--trailer"),
        OsStr::new(&trailer),
        OsStr::new("--"),
    ];
    commit.extend(paths.iter().map(|path| path.as_os_str()));
    git_step(worktree, &commit, &environment)?;

    run(worktree, ["rev-parse", "--verify", "HEAD"])
}

/// Runs one git step; a failure becomes the text git printed, for the agent to act on.
fn git_step(
    worktree: &Path,
    arguments: &[&OsStr],
    environment: &[(&str, &str)],
) -> Result<(), Error> {
    let (arguments, output) = execute_with(worktree, arguments, environment)?;
    if output.success {
        return Ok(());
    }

    let printed = [output.stderr.as_str(), output.stdout.as_str()]
        .iter()
        .filter(|part| !part.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("\n");
    let command = arguments
        .first()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());

    Err(Error::Invalid(format!("git {command} failed: {printed}")))
}

pub fn branch_delete(root: &Path, branch: &str) -> Result<(), Error> {
    run(root, ["branch", "-D", "--end-of-options", branch])?;

    Ok(())
}

/// Adds `line` to `.git/info/exclude` unless it is already there. The file is shared
/// by linked worktrees, so it lives in the common git folder.
pub fn add_exclude_line(root: &Path, line: &str) -> Result<(), Error> {
    let common = PathBuf::from(run(root, ["rev-parse", "--git-common-dir"])?);
    let common = if common.is_absolute() {
        common
    } else {
        root.join(common)
    };

    let info = common.join("info");
    let path = info.join("exclude");
    let io_error = |action: &str| {
        let action = format!("{action} {}", path.display());
        move |source| Error::Io { action, source }
    };

    let existing = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(io_error("read")(error)),
    };
    if existing.lines().any(|existing_line| existing_line == line) {
        return Ok(());
    }

    std::fs::create_dir_all(&info).map_err(io_error("create the folder of"))?;

    let separator = if existing.is_empty() || existing.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    let mut file = std::fs::File::options()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(io_error("open"))?;
    writeln!(file, "{separator}{line}").map_err(io_error("write"))?;

    Ok(())
}

/// A stable 64-bit hash (FNV-1a). `DefaultHasher` may change between Rust releases, and
/// fingerprints must survive a daemon restart.
#[derive(Debug, Clone, Copy)]
pub struct Fingerprint(u64);

impl Default for Fingerprint {
    fn default() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
}

impl Fingerprint {
    pub fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 ^= u64::from(*byte);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }

    pub fn write_u64(&mut self, value: u64) {
        self.write(&value.to_le_bytes());
    }

    /// Writes the length first, so `("ab", "c")` and `("a", "bc")` differ.
    pub fn write_text(&mut self, bytes: &[u8]) {
        self.write_u64(bytes.len() as u64);
        self.write(bytes);
    }

    pub fn finish(self) -> u64 {
        self.0
    }
}

/// How many files and lines a task diff may still carry. Share one value between the
/// worktrees of a diff, in the order they are listed.
#[derive(Debug, Clone, Copy)]
pub struct DiffBudget {
    files: usize,
    lines: usize,
    /// The most lines one file keeps.
    per_file: usize,
}

impl Default for DiffBudget {
    fn default() -> Self {
        Self {
            files: DIFF_FILES,
            lines: DIFF_LINES,
            per_file: DIFF_LINES_PER_FILE,
        }
    }
}

impl DiffBudget {
    /// No cap on files or lines; for reading one file in full.
    pub fn unlimited() -> Self {
        Self {
            files: usize::MAX,
            lines: usize::MAX,
            per_file: usize::MAX,
        }
    }
}

/// One changed file of a worktree, before it is attributed to an agent.
#[derive(Debug, Clone)]
pub struct ChangedFile {
    /// The path as git printed it; `diff.path` is the lossy form.
    pub raw_path: Vec<u8>,
    /// `agent` is `None`. A file past the file budget or a folded file has no hunks.
    pub diff: FileDiff,
}

/// What a read of a diff does with the files that qualify for a [`Fold`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Folding {
    /// Leaves out their lines.
    Fold,
    /// Marks them and keeps their lines.
    Tag,
    /// Folds no file.
    Off,
}

thread_local! {
    static UNFOLDED: Cell<bool> = const { Cell::new(false) };
}

/// Runs `work` with the diffs of this thread read without folds, as before folds
/// existed. Lets a test show that folding changes no digest and no fingerprint.
#[doc(hidden)]
pub fn unfolded<T>(work: impl FnOnce() -> T) -> T {
    struct Restore(bool);

    impl Drop for Restore {
        fn drop(&mut self) {
            UNFOLDED.set(self.0);
        }
    }

    let _restore = Restore(UNFOLDED.replace(true));

    work()
}

/// Git needs a NUL byte in the first 8 KiB to call a file binary.
const DIFF_BINARY_SNIFF: usize = 8192;

/// Marks the start of a commit in the attribution log; unlikely inside a path.
const COMMIT_MARK: &[u8] = b"\x01\x02swarm-commit\x02\x01";

/// What a diff of a worktree compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffScope {
    /// The working tree against `base`: committed, uncommitted and untracked work.
    WorkingTree,
    /// The tip commit against `base`: commits only.
    Committed,
}

/// What `worktree` changed since `base`, as reviewable files: tracked changes from
/// git's patch, and for [`DiffScope::WorkingTree`] untracked files as added files.
/// Sorted by path. [`DiffScope::Committed`] reads the commit `tip`. Spends `budget` on
/// the hunk lines; files and lines past it are still counted and hashed. A file that
/// qualifies for a [`Fold`] comes without lines and spends only a file of the budget.
/// Retries once when the worktree changes while git runs.
pub fn worktree_diff(
    worktree: &Path,
    base: &str,
    tip: &str,
    scope: DiffScope,
    budget: &mut DiffBudget,
) -> Result<Vec<ChangedFile>, Error> {
    let folding = if UNFOLDED.get() {
        Folding::Off
    } else {
        Folding::Fold
    };

    read_with_retry(worktree, (base, tip), scope, (None, folding), budget)
}

/// One file of what [`worktree_diff`] reads, with its lines also when it is folded; its
/// `fold` stays set. `None` when the diff does not hold the path. Reads only that path.
/// `path` may be the lossy form of a name that is not UTF-8, see [`raw_path_of`].
pub fn worktree_file(
    worktree: &Path,
    base: &str,
    tip: &str,
    scope: DiffScope,
    path: &Path,
    budget: &mut DiffBudget,
) -> Result<Option<ChangedFile>, Error> {
    let Some(requested) = diff_path(path) else {
        return Ok(None);
    };
    let Some(only) = raw_path_of(worktree, (base, tip), scope, requested)? else {
        return Ok(None);
    };

    let files = read_with_retry(
        worktree,
        (base, tip),
        scope,
        (Some(&only), Folding::Tag),
        budget,
    )?;

    Ok(files.into_iter().next())
}

/// The bytes of a path that is relative, plain and could be in a diff. Anything else
/// (`..`, an absolute path, `./a`) names no file of the worktree.
fn diff_path(path: &Path) -> Option<Vec<u8>> {
    let plain = path
        .components()
        .all(|component| matches!(component, Component::Normal(_)));
    let bytes = path.as_os_str().as_bytes();

    (plain && !bytes.is_empty() && !bytes.contains(&0)).then(|| bytes.to_vec())
}

/// The bytes of the changed path that `requested` names. A diff lists a name that is not
/// UTF-8 with replacement characters, so those bytes are looked up among the changed paths.
/// `None` when no changed path has that form, or when more than one has.
fn raw_path_of(
    worktree: &Path,
    revisions: (&str, &str),
    scope: DiffScope,
    requested: Vec<u8>,
) -> Result<Option<Vec<u8>>, Error> {
    const REPLACEMENT: &[u8] = "\u{fffd}".as_bytes();

    // Any other name is its own lossy form.
    if !requested
        .windows(REPLACEMENT.len())
        .any(|part| part == REPLACEMENT)
    {
        return Ok(Some(requested));
    }

    let mut same_form = changed_paths(worktree, revisions, scope)?
        .into_iter()
        .filter(|raw| String::from_utf8_lossy(raw).as_bytes() == requested.as_slice());
    let found = same_form.next();

    Ok(found.filter(|_| same_form.next().is_none()))
}

/// Every path a read of the diff lists, as git prints it. Reads no lines.
fn changed_paths(
    worktree: &Path,
    revisions: (&str, &str),
    scope: DiffScope,
) -> Result<Vec<Vec<u8>>, Error> {
    let numstat = diff_command(worktree, revisions, scope, None, &["--numstat", "-z"])?;
    let entries = numstat_entries(&numstat)
        .ok_or_else(|| Error::Invalid("git printed a line count that cannot be read".to_owned()))?;
    let mut paths: Vec<Vec<u8>> = entries
        .into_iter()
        .map(|entry| entry.path.to_vec())
        .collect();

    if scope == DiffScope::WorkingTree {
        paths.extend(untracked_paths(worktree, None)?);
    }

    paths.sort_unstable();
    paths.dedup();

    Ok(paths)
}

/// Reads again once when the worktree changed while git ran.
fn read_with_retry(
    worktree: &Path,
    revisions: (&str, &str),
    scope: DiffScope,
    (only, folding): (Option<&[u8]>, Folding),
    budget: &mut DiffBudget,
) -> Result<Vec<ChangedFile>, Error> {
    for _ in 0..2 {
        let mut attempt = *budget;

        if let Some(files) =
            read_worktree_diff(worktree, revisions, scope, (only, folding), &mut attempt)?
        {
            *budget = attempt;

            return Ok(files);
        }
    }

    Err(Error::Invalid(
        "the files changed while the diff was read; try again".to_owned(),
    ))
}

/// One path of the diff, before it is read.
enum Item {
    Tracked {
        path: Vec<u8>,
        /// The patch blocks of the path, as ranges of the patch. Two when a file
        /// became a symlink or the other way round.
        blocks: Vec<std::ops::Range<usize>>,
        /// `None` for a binary file.
        added: Option<u32>,
        deleted: u32,
    },
    Untracked {
        path: Vec<u8>,
    },
}

impl Item {
    fn path(&self) -> &[u8] {
        match self {
            Item::Tracked { path, .. } | Item::Untracked { path } => path,
        }
    }
}

/// With `only`, reads that path alone. `None` when the patch and the numstat disagree.
fn read_worktree_diff(
    worktree: &Path,
    (base, tip): (&str, &str),
    scope: DiffScope,
    (only, folding): (Option<&[u8]>, Folding),
    budget: &mut DiffBudget,
) -> Result<Option<Vec<ChangedFile>>, Error> {
    let numstat = diff_command(worktree, (base, tip), scope, only, &["--numstat", "-z"])?;
    let patch = diff_command(
        worktree,
        (base, tip),
        scope,
        only,
        &["-p", "-U3", "--full-index", "--inter-hunk-context=0"],
    )?;

    let Some(mut items) = tracked_items(&numstat, &patch) else {
        return Ok(None);
    };

    if scope == DiffScope::WorkingTree {
        let untracked = untracked_paths(worktree, only)?;
        items.retain(|item| match item {
            Item::Tracked { path, .. } => !untracked.contains(path),
            Item::Untracked { .. } => true,
        });
        items.extend(untracked.into_iter().map(|path| Item::Untracked { path }));
    }

    // A path pattern can match a whole folder.
    if let Some(only) = only {
        items.retain(|item| item.path() == only);
    }
    items.sort_by(|one, other| one.path().cmp(other.path()));

    let folds = if folding == Folding::Off {
        HashMap::new()
    } else {
        let paths: Vec<&[u8]> = items.iter().map(Item::path).collect();

        folds::marked(
            worktree,
            (scope == DiffScope::Committed).then_some(tip),
            &paths,
        )?
    };

    let mut untracked_budget = MAX_TOTAL_BYTES;
    let mut untracked_seen = 0;
    let mut files = Vec::with_capacity(items.len());

    for item in &items {
        let mut collector = Collector::new(budget, folds.get(item.path()).copied(), folding);

        let file = match item {
            Item::Tracked {
                path,
                blocks,
                added,
                deleted,
            } => {
                let Some(file) = tracked_file(
                    worktree,
                    path,
                    blocks.iter().map(|block| &patch[block.clone()]),
                    (*added, *deleted),
                    &mut collector,
                ) else {
                    return Ok(None);
                };

                file
            }
            Item::Untracked { path } => {
                let readable = untracked_seen < MAX_UNTRACKED_FILES;
                untracked_seen += 1;

                let Some(file) = untracked_file(
                    worktree,
                    path,
                    readable,
                    &mut untracked_budget,
                    &mut collector,
                ) else {
                    continue;
                };

                file
            }
        };

        files.push(collector.finish(worktree, scope, file, budget));
    }

    Ok(Some(files))
}

fn diff_command(
    worktree: &Path,
    (base, tip): (&str, &str),
    scope: DiffScope,
    only: Option<&[u8]>,
    options: &[&str],
) -> Result<Vec<u8>, Error> {
    // `diff-index` never writes the index, so it cannot block the agent's own git.
    let command = match scope {
        DiffScope::WorkingTree => "diff-index",
        DiffScope::Committed => "diff",
    };
    let mut arguments: Vec<&str> = vec![
        command,
        "--no-renames",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--src-prefix=a/",
        "--dst-prefix=b/",
    ];
    arguments.extend_from_slice(options);
    arguments.extend(["--end-of-options", base]);
    if scope == DiffScope::Committed {
        arguments.push(tip);
    }
    arguments.push("--");

    let pathspec = only.map(literal_pathspec);
    let (arguments, output) = execute(
        worktree,
        arguments
            .into_iter()
            .map(OsStr::new)
            .chain(pathspec.as_deref()),
    )?;
    if !output.success {
        return Err(failure(&arguments, &output));
    }

    Ok(output.raw)
}

/// Matches the path as it is: no globs, no magic.
fn literal_pathspec(path: &[u8]) -> OsString {
    let mut pathspec = OsString::from(":(literal)");
    pathspec.push(OsStr::from_bytes(path));

    pathspec
}

fn untracked_paths(worktree: &Path, only: Option<&[u8]>) -> Result<HashSet<Vec<u8>>, Error> {
    let pathspec = only.map(literal_pathspec);
    let (arguments, output) = execute(
        worktree,
        ["ls-files", "--others", "--exclude-standard", "-z", "--"]
            .map(OsStr::new)
            .into_iter()
            .chain(pathspec.as_deref()),
    )?;
    if !output.success {
        return Err(failure(&arguments, &output));
    }

    Ok(output
        .raw
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(<[u8]>::to_vec)
        .collect())
}

/// One entry of a NUL-separated numstat, as the bytes git printed.
struct NumstatEntry<'a> {
    added: &'a [u8],
    deleted: &'a [u8],
    path: &'a [u8],
}

/// The entries of a NUL-separated numstat. `None` when an entry has fewer parts.
fn numstat_entries(counts: &[u8]) -> Option<Vec<NumstatEntry<'_>>> {
    let mut entries = Vec::new();

    for entry in counts
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        let mut parts = entry.splitn(3, |byte| *byte == b'\t');
        let (Some(added), Some(deleted), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            return None;
        };

        entries.push(NumstatEntry {
            added,
            deleted,
            path,
        });
    }

    Some(entries)
}

/// Pairs the NUL-separated numstat with the patch blocks, which come in the same order.
/// Git quotes unusual paths in patch headers, so the numstat gives the exact path.
fn tracked_items(counts: &[u8], diff: &[u8]) -> Option<Vec<Item>> {
    let entries: Vec<(Vec<u8>, Option<u32>, u32)> = numstat_entries(counts)?
        .into_iter()
        .map(|entry| {
            let added = (entry.added != b"-").then(|| parse_count(entry.added));

            (entry.path.to_vec(), added, parse_count(entry.deleted))
        })
        .collect();

    // (header line, range) of each block; blocks of one path share their header.
    let mut blocks: Vec<(&[u8], std::ops::Range<usize>)> = Vec::new();
    let mut offset = 0;
    for line in diff.split_inclusive(|byte| *byte == b'\n') {
        if line.starts_with(b"diff --git ") {
            let header = line.strip_suffix(b"\n").unwrap_or(line);

            blocks.push((header, offset..offset + line.len()));
        } else if let Some((_, range)) = blocks.last_mut() {
            range.end = offset + line.len();
        }
        offset += line.len();
    }

    let mut groups: Vec<(&[u8], Vec<std::ops::Range<usize>>)> = Vec::new();
    for (header, range) in blocks {
        match groups.last_mut() {
            Some((last, ranges)) if *last == header => ranges.push(range),
            _ => groups.push((header, vec![range])),
        }
    }

    if groups.len() != entries.len() {
        return None;
    }

    let mut items = Vec::with_capacity(entries.len());
    for ((path, added, deleted), (header, ranges)) in entries.into_iter().zip(groups) {
        if !header_names(header, &path) {
            return None;
        }

        items.push(Item::Tracked {
            path,
            blocks: ranges,
            added,
            deleted,
        });
    }

    Some(items)
}

/// False when an unquoted header names another path. A quoted header cannot be checked
/// without unescaping it, and its order and count already matched.
fn header_names(header: &[u8], path: &[u8]) -> bool {
    let Some(rest) = header.strip_prefix(b"diff --git ") else {
        return false;
    };
    if rest.starts_with(b"\"") {
        return true;
    }

    let mut expected = b"a/".to_vec();
    expected.extend_from_slice(path);
    expected.extend_from_slice(b" b/");
    expected.extend_from_slice(path);

    rest == expected.as_slice()
}

/// Collects the lines of one file under the caps while hashing all of them.
struct Collector {
    digest: Fingerprint,
    hunks: Vec<DiffHunk>,
    pending: Option<DiffHunk>,
    kept: usize,
    limit: usize,
    truncated: bool,
    additions: u32,
    deletions: u32,
    last_kept: bool,
    /// The file was not read; its size and mtime stand in for its content.
    left_out: bool,
    /// Set by name or attribute, which are known before the lines are read.
    marked: Option<Fold>,
    folding: Folding,
}

impl Collector {
    fn new(budget: &DiffBudget, marked: Option<Fold>, folding: Folding) -> Self {
        let limit = if budget.files == 0 {
            0
        } else {
            budget.per_file.min(budget.lines)
        };

        Self {
            digest: Fingerprint::default(),
            hunks: Vec::new(),
            pending: None,
            kept: 0,
            limit,
            truncated: false,
            additions: 0,
            deletions: 0,
            last_kept: false,
            left_out: false,
            marked,
            folding,
        }
    }

    /// The lines are only counted and hashed.
    fn hidden(&self) -> bool {
        self.folding == Folding::Fold && self.marked.is_some()
    }

    /// A header line of the file block (modes, blob hashes), hashed but never shown.
    fn header(&mut self, line: &[u8]) {
        self.digest.write_text(line);
    }

    /// The file is too large or over a cap, so it is shown without lines.
    fn leave_out(&mut self) {
        self.truncated = true;
        self.left_out = true;
    }

    fn start_hunk(&mut self, hunk: DiffHunk) {
        for number in [
            hunk.old_start,
            hunk.old_lines,
            hunk.new_start,
            hunk.new_lines,
        ] {
            self.digest.write_u64(u64::from(number));
        }
        self.digest.write_text(hunk.section.as_bytes());

        self.pending = Some(hunk);
    }

    fn push(&mut self, kind: DiffLineKind, text: &[u8]) {
        self.digest.write(&[match kind {
            DiffLineKind::Context => 0,
            DiffLineKind::Added => 1,
            DiffLineKind::Deleted => 2,
            DiffLineKind::NoNewline => 3,
        }]);
        self.digest.write_text(text);

        if kind == DiffLineKind::NoNewline {
            // The marker follows the line it belongs to, whatever the caps are.
            if self.last_kept
                && let Some(hunk) = self.hunks.last_mut()
            {
                hunk.lines.push(DiffLine {
                    kind,
                    text: String::new(),
                });
            }

            return;
        }

        match kind {
            DiffLineKind::Added => self.additions = self.additions.saturating_add(1),
            DiffLineKind::Deleted => self.deletions = self.deletions.saturating_add(1),
            DiffLineKind::Context | DiffLineKind::NoNewline => {}
        }

        if self.hidden() {
            return;
        }

        if self.kept >= self.limit {
            self.truncated = true;
            self.last_kept = false;

            return;
        }
        self.kept += 1;
        self.last_kept = true;

        if let Some(hunk) = self.pending.take() {
            self.hunks.push(hunk);
        }
        let Some(hunk) = self.hunks.last_mut() else {
            return;
        };

        hunk.lines.push(DiffLine {
            kind,
            text: cut_line(text),
        });
    }

    fn finish(
        self,
        worktree: &Path,
        scope: DiffScope,
        mut file: FileDiff,
        budget: &mut DiffBudget,
    ) -> ChangedFile {
        let mut digest = self.digest;
        digest.write_u64(u64::from(file.binary));

        let large = self.additions.saturating_add(self.deletions) > FOLD_LINES;
        let fold = if file.binary || self.left_out || self.folding == Folding::Off {
            None
        } else {
            self.marked.or(large.then_some(Fold::Large))
        };
        let (hunks, kept, truncated) = if fold.is_some() && self.folding == Folding::Fold {
            (Vec::new(), 0, false)
        } else {
            (self.hunks, self.kept, self.truncated)
        };

        // A committed binary change shows in its blob hashes; the working tree has none.
        let by_stat = scope == DiffScope::WorkingTree && file.binary;
        if (by_stat || self.left_out)
            && let Ok(meta) = std::fs::symlink_metadata(worktree.join(&file.path))
        {
            digest.write_u64(meta.len());
            digest.write_u64(meta.mtime().cast_unsigned());
            digest.write_u64(meta.mtime_nsec().cast_unsigned());
        }

        budget.files = budget.files.saturating_sub(1);
        budget.lines = budget.lines.saturating_sub(kept);

        file.hunks = hunks;
        file.truncated |= truncated;
        if !file.binary {
            file.additions = self.additions;
            file.deletions = self.deletions;
        }
        file.digest = digest.finish();
        file.fold = fold;

        ChangedFile {
            raw_path: file.path.as_os_str().as_bytes().to_vec(),
            diff: file,
        }
    }
}

/// Cuts at [`DIFF_LINE_BYTES`] on a character boundary. Invalid UTF-8 turns into
/// replacement characters first.
fn cut_line(text: &[u8]) -> String {
    let text = String::from_utf8_lossy(text);
    if text.len() <= DIFF_LINE_BYTES {
        return text.into_owned();
    }

    let mut end = DIFF_LINE_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }

    text[..end].to_owned()
}

fn blank_file(worktree: &Path, raw_path: &[u8], change: FileChange, binary: bool) -> FileDiff {
    FileDiff {
        worktree: worktree.to_owned(),
        path: PathBuf::from(String::from_utf8_lossy(raw_path).into_owned()),
        agent: None,
        change,
        mode_change: None,
        additions: 0,
        deletions: 0,
        binary,
        hunks: Vec::new(),
        truncated: false,
        digest: 0,
        fold: None,
    }
}

/// Reads the patch blocks of one tracked path. `None` when the line counts differ from
/// the numstat, which means the worktree changed between the two git calls.
fn tracked_file<'a>(
    worktree: &Path,
    path: &[u8],
    blocks: impl Iterator<Item = &'a [u8]>,
    (added, deleted): (Option<u32>, u32),
    collector: &mut Collector,
) -> Option<FileDiff> {
    let (mut created, mut removed) = (false, false);
    let (mut old_mode, mut new_mode) = (None, None);

    for block in blocks {
        let mut in_hunks = false;

        for line in block.split_inclusive(|byte| *byte == b'\n').skip(1) {
            let line = line.strip_suffix(b"\n").unwrap_or(line);

            if line.starts_with(b"@@ ") {
                in_hunks = true;
                if let Some(hunk) = parse_hunk_header(line) {
                    collector.start_hunk(hunk);
                }

                continue;
            }

            if !in_hunks {
                created |= line.starts_with(b"new file mode ");
                removed |= line.starts_with(b"deleted file mode ");
                old_mode = old_mode.or_else(|| parse_mode(line, b"old mode "));
                new_mode = new_mode.or_else(|| parse_mode(line, b"new mode "));
                collector.header(line);

                continue;
            }

            match line.first() {
                Some(b'\\') => collector.push(DiffLineKind::NoNewline, b""),
                Some(b'+') => collector.push(DiffLineKind::Added, &line[1..]),
                Some(b'-') => collector.push(DiffLineKind::Deleted, &line[1..]),
                Some(b' ') => collector.push(DiffLineKind::Context, &line[1..]),
                None => collector.push(DiffLineKind::Context, line),
                Some(_) => {}
            }
        }
    }

    let change = match (created, removed) {
        (true, false) => FileChange::Added,
        (false, true) => FileChange::Deleted,
        _ => FileChange::Modified,
    };

    let binary = added.is_none();
    if !binary && (Some(collector.additions) != added || collector.deletions != deleted) {
        return None;
    }

    let mut file = blank_file(worktree, path, change, binary);
    file.mode_change = old_mode.zip(new_mode);

    Some(file)
}

/// The octal mode in a `old mode 100644` style header line.
fn parse_mode(line: &[u8], prefix: &[u8]) -> Option<u32> {
    let text = std::str::from_utf8(line.strip_prefix(prefix)?).ok()?;

    u32::from_str_radix(text.trim(), 8).ok()
}

/// `@@ -1,2 +3,4 @@ section`
fn parse_hunk_header(line: &[u8]) -> Option<DiffHunk> {
    let line = String::from_utf8_lossy(line);
    let rest = line.strip_prefix("@@ ")?;
    let (ranges, section) = rest.split_once(" @@")?;
    let (old, new) = ranges.split_once(' ')?;

    let range = |text: &str, sign: char| -> Option<(u32, u32)> {
        let text = text.strip_prefix(sign)?;
        match text.split_once(',') {
            Some((start, count)) => Some((start.parse().ok()?, count.parse().ok()?)),
            None => Some((text.parse().ok()?, 1)),
        }
    };
    let ((old_start, old_lines), (new_start, new_lines)) = (range(old, '-')?, range(new, '+')?);

    Some(DiffHunk {
        old_start,
        old_lines,
        new_start,
        new_lines,
        section: cut_line(section.strip_prefix(' ').unwrap_or(section).as_bytes()),
        lines: Vec::new(),
    })
}

/// An untracked path as an added file. `None` when it vanished while reading.
fn untracked_file(
    worktree: &Path,
    raw_path: &[u8],
    readable: bool,
    budget: &mut u64,
    collector: &mut Collector,
) -> Option<FileDiff> {
    let path = worktree.join(OsStr::from_bytes(raw_path));
    let meta = std::fs::symlink_metadata(&path).ok()?;

    let text_file = |binary| blank_file(worktree, raw_path, FileChange::Added, binary);

    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(&path).ok()?;

        collector.start_hunk(added_hunk(1));
        collector.push(DiffLineKind::Added, target.as_os_str().as_bytes());

        return Some(text_file(false));
    }

    // A FIFO or a folder (a nested repository) is never opened.
    if !meta.is_file() {
        return Some(text_file(true));
    }

    if !readable || meta.len() > MAX_COUNTED_BYTES || *budget == 0 {
        collector.leave_out();

        return Some(text_file(false));
    }

    let mut bytes = Vec::new();
    let read = std::fs::File::open(&path)
        .and_then(|file| file.take(MAX_COUNTED_BYTES + 1).read_to_end(&mut bytes));
    if read.is_err() {
        collector.leave_out();

        return Some(text_file(false));
    }

    *budget = budget.saturating_sub(bytes.len() as u64);
    if bytes[..bytes.len().min(DIFF_BINARY_SNIFF)].contains(&0) {
        return Some(text_file(true));
    }
    if bytes.len() as u64 > MAX_COUNTED_BYTES {
        collector.leave_out();

        return Some(text_file(false));
    }

    let missing_newline = bytes.last().is_some_and(|last| *last != b'\n');
    let mut lines: Vec<&[u8]> = bytes.split(|byte| *byte == b'\n').collect();
    if lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }

    if !lines.is_empty() {
        collector.start_hunk(added_hunk(u32::try_from(lines.len()).unwrap_or(u32::MAX)));
    }
    for line in lines {
        collector.push(DiffLineKind::Added, line);
    }
    if missing_newline {
        collector.push(DiffLineKind::NoNewline, b"");
    }

    Some(text_file(false))
}

fn added_hunk(lines: u32) -> DiffHunk {
    DiffHunk {
        old_start: 0,
        old_lines: 0,
        new_start: 1,
        new_lines: lines,
        section: String::new(),
        lines: Vec::new(),
    }
}

/// The agent behind the newest commit in `base..HEAD` that carries a `Swarm-Agent`
/// trailer and touched the path.
pub fn attribution(worktree: &Path, base: &str) -> Result<HashMap<Vec<u8>, String>, Error> {
    attribution_at(worktree, base, "HEAD")
}

/// Like [`attribution`], for the commits in `base..tip`.
pub fn attribution_at(
    worktree: &Path,
    base: &str,
    tip: &str,
) -> Result<HashMap<Vec<u8>, String>, Error> {
    let format = "--format=%x01%x02swarm-commit%x02%x01%(trailers:key=Swarm-Agent,valueonly,unfold,separator=%x03)";
    let range = format!("{base}..{tip}");

    let (arguments, output) = execute(
        worktree,
        [
            "log",
            "-z",
            "--name-only",
            "--no-renames",
            format,
            "--end-of-options",
            &range,
        ],
    )?;
    if !output.success {
        return Err(failure(&arguments, &output));
    }

    let mut agents = HashMap::new();
    let mut current: Option<String> = None;

    for token in output.raw.split(|byte| *byte == 0) {
        if let Some(trailer) = token.strip_prefix(COMMIT_MARK) {
            let trailer = String::from_utf8_lossy(trailer);
            let name = trailer.split('\u{3}').next().unwrap_or("").trim();

            current = (!name.is_empty()).then(|| name.to_owned());

            continue;
        }

        let path = token.strip_prefix(b"\n").unwrap_or(token);
        if let (Some(agent), false) = (&current, path.is_empty()) {
            // The log lists the newest commit first.
            agents.entry(path.to_vec()).or_insert_with(|| agent.clone());
        }
    }

    Ok(agents)
}

/// The lines of a text file as the diff shows them, or `None` for a missing, binary,
/// huge or unreadable file. A symlink is one line, its target, like git sees it. A path
/// that leaves `worktree` through a linked folder is unreadable.
pub fn working_file_lines(worktree: &Path, path: &Path) -> Option<Vec<String>> {
    let full = worktree.join(path);
    let meta = std::fs::symlink_metadata(&full).ok()?;

    let root = worktree.canonicalize().ok()?;
    if !full.parent()?.canonicalize().ok()?.starts_with(&root) {
        return None;
    }

    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(&full).ok()?;

        return Some(vec![cut_line(target.as_os_str().as_bytes())]);
    }

    let file = open_regular(&full)?;
    if file.metadata().ok()?.len() > MAX_COUNTED_BYTES {
        return None;
    }

    let mut bytes = Vec::new();
    file.take(MAX_COUNTED_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_COUNTED_BYTES {
        return None;
    }

    text_lines(&bytes)
}

/// Opens a regular file without waiting and without following a link. A worker can swap
/// the path for a FIFO or a link after it was checked, so the opened descriptor is
/// checked too.
fn open_regular(path: &Path) -> Option<std::fs::File> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .ok()?;

    file.metadata().ok()?.is_file().then_some(file)
}

/// Like [`working_file_lines`] for the file as `revision` has it. `None` also when the
/// revision has no such file.
pub fn blob_lines(
    worktree: &Path,
    revision: &str,
    path: &Path,
) -> Result<Option<Vec<String>>, Error> {
    let mut spec = OsString::from(format!("{revision}:"));
    spec.push(path);

    let (_, size) = execute(worktree, [OsStr::new("cat-file"), OsStr::new("-s"), &spec])?;
    let too_big = size
        .stdout
        .parse::<u64>()
        .map_or(true, |size| size > MAX_COUNTED_BYTES);
    if !size.success || too_big {
        return Ok(None);
    }

    let (_, blob) = execute(
        worktree,
        [OsStr::new("cat-file"), OsStr::new("blob"), &spec],
    )?;
    if !blob.success {
        return Ok(None);
    }

    Ok(text_lines(&blob.raw))
}

fn text_lines(bytes: &[u8]) -> Option<Vec<String>> {
    if bytes[..bytes.len().min(DIFF_BINARY_SNIFF)].contains(&0) {
        return None;
    }

    let mut lines: Vec<&[u8]> = bytes.split(|byte| *byte == b'\n').collect();
    if lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }

    Some(lines.into_iter().map(cut_line).collect())
}

/// One changed file of a commit range, for the story check. Nothing is capped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedLines {
    /// Repo-relative, lossy UTF-8.
    pub path: String,
    pub change: FileChange,
    /// Only a ref without lines can cover it: deleted, binary, submodule, mode-only, no
    /// hunks, or empty at the tip.
    pub whole_only: bool,
    /// Inclusive new-side line ranges of added lines.
    pub added: Vec<(u32, u32)>,
    /// The new-side line that stands for each run of deleted lines that no added line
    /// replaced.
    pub deletions: Vec<u32>,
}

/// The files that differ between `base` and `tip`, as line ranges of the new side.
pub fn changed_files(worktree: &Path, base: &str, tip: &str) -> Result<Vec<ChangedLines>, Error> {
    let numstat = diff_command(
        worktree,
        (base, tip),
        DiffScope::Committed,
        None,
        &["--numstat", "-z"],
    )?;
    let patch = diff_command(
        worktree,
        (base, tip),
        DiffScope::Committed,
        None,
        &["-p", "-U0", "--full-index"],
    )?;
    let items = tracked_items(&numstat, &patch).ok_or_else(|| {
        Error::Invalid("the diff of the task changed while it was read".to_owned())
    })?;

    let mut files = Vec::with_capacity(items.len());
    for item in &items {
        let Item::Tracked {
            path,
            blocks,
            added,
            ..
        } = item
        else {
            continue;
        };

        let blocks = blocks.iter().map(|block| &patch[block.clone()]);

        files.push(changed_lines(worktree, tip, path, blocks, added.is_none())?);
    }

    Ok(files)
}

/// How one path differs between two commits, as zero-context hunks without rows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PathChange {
    /// The path is not a file at the newer commit.
    pub deleted: bool,
    /// Any difference at all: lines, mode or binary content.
    pub differs: bool,
    /// Counts only; `lines` is empty.
    pub hunks: Vec<DiffHunk>,
}

/// How each path that differs between the commits `older` and `newer` differs, by
/// lossy UTF-8 path. A path that is not in the map did not change.
pub fn path_changes(
    worktree: &Path,
    older: &str,
    newer: &str,
) -> Result<HashMap<String, PathChange>, Error> {
    let numstat = diff_command(
        worktree,
        (older, newer),
        DiffScope::Committed,
        None,
        &["--numstat", "-z"],
    )?;
    let patch = diff_command(
        worktree,
        (older, newer),
        DiffScope::Committed,
        None,
        &["-p", "-U0"],
    )?;
    let items = tracked_items(&numstat, &patch).ok_or_else(|| {
        Error::Invalid("the diff between the two commits changed while it was read".to_owned())
    })?;

    let mut changes = HashMap::with_capacity(items.len());
    for item in &items {
        let Item::Tracked { path, blocks, .. } = item else {
            continue;
        };

        let mut change = PathChange {
            differs: true,
            ..PathChange::default()
        };
        for block in blocks {
            read_path_change(&patch[block.clone()], &mut change);
        }
        changes.insert(String::from_utf8_lossy(path).into_owned(), change);
    }

    Ok(changes)
}

fn read_path_change(block: &[u8], change: &mut PathChange) {
    let mut in_hunks = false;

    for line in block.split(|byte| *byte == b'\n') {
        if line.starts_with(b"@@ ") {
            in_hunks = true;
            change.hunks.extend(parse_hunk_header(line));
        } else if !in_hunks && line.starts_with(b"deleted file mode ") {
            change.deleted = true;
        }
    }
}

/// Header lines of a patch block that end in a file mode.
const GITLINK_HEADERS: [&[u8]; 5] = [
    b"old mode ",
    b"new mode ",
    b"new file mode ",
    b"deleted file mode ",
    b"index ",
];

fn changed_lines<'a>(
    worktree: &Path,
    tip: &str,
    path: &[u8],
    blocks: impl Iterator<Item = &'a [u8]>,
    binary: bool,
) -> Result<ChangedLines, Error> {
    let (mut created, mut removed, mut gitlink) = (false, false, false);
    let mut hunks = Vec::new();

    for block in blocks {
        let mut in_hunks = false;

        for line in block.split_inclusive(|byte| *byte == b'\n').skip(1) {
            let line = line.strip_suffix(b"\n").unwrap_or(line);

            if line.starts_with(b"@@ ") {
                in_hunks = true;
                hunks.extend(parse_hunk_header(line));
            } else if !in_hunks {
                created |= line.starts_with(b"new file mode ");
                removed |= line.starts_with(b"deleted file mode ");
                gitlink |= GITLINK_HEADERS
                    .iter()
                    .any(|header| line.starts_with(header))
                    && line.ends_with(b" 160000");
            }
        }
    }

    let change = match (created, removed) {
        (true, false) => FileChange::Added,
        (false, true) => FileChange::Deleted,
        _ => FileChange::Modified,
    };
    let mut file = ChangedLines {
        path: String::from_utf8_lossy(path).into_owned(),
        change,
        whole_only: binary || gitlink || change == FileChange::Deleted || hunks.is_empty(),
        added: Vec::new(),
        deletions: Vec::new(),
    };
    if file.whole_only {
        return Ok(file);
    }

    let mut tip_lines = None;
    for hunk in &hunks {
        if hunk.new_lines > 0 {
            file.added
                .push((hunk.new_start, hunk.new_start + hunk.new_lines - 1));

            continue;
        }
        if hunk.old_lines == 0 {
            continue;
        }

        let lines = if let Some(lines) = tip_lines {
            lines
        } else {
            let shape = blob_shape_of(worktree, tip, OsStr::from_bytes(path))?;
            let lines = shape.map_or(0, |shape| shape.lines);
            tip_lines = Some(lines);

            lines
        };
        if lines == 0 {
            file.whole_only = true;
            file.deletions.clear();

            break;
        }

        let before = hunk.new_start;
        let anchor = if before < lines { before + 1 } else { before };
        if !file.deletions.contains(&anchor) {
            file.deletions.push(anchor);
        }
    }

    Ok(file)
}

/// The size of a file at a revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlobShape {
    pub lines: u32,
    pub binary: bool,
}

/// The shape of the file at `revision`. `None` when the path is not a file there.
pub fn blob_shape(worktree: &Path, revision: &str, path: &str) -> Result<Option<BlobShape>, Error> {
    blob_shape_of(worktree, revision, OsStr::new(path))
}

fn blob_shape_of(
    worktree: &Path,
    revision: &str,
    path: &OsStr,
) -> Result<Option<BlobShape>, Error> {
    let mut spec = OsString::from(format!("{revision}:"));
    spec.push(path);

    let (_, blob) = execute(
        worktree,
        [OsStr::new("cat-file"), OsStr::new("blob"), &spec],
    )?;
    if !blob.success {
        return Ok(None);
    }

    let bytes = &blob.raw;
    let newlines = bytes.split(|byte| *byte == b'\n').count().saturating_sub(1);
    let unfinished = !bytes.is_empty() && bytes.last() != Some(&b'\n');

    Ok(Some(BlobShape {
        lines: u32::try_from(newlines + usize::from(unfinished)).unwrap_or(u32::MAX),
        binary: bytes[..bytes.len().min(DIFF_BINARY_SNIFF)].contains(&0),
    }))
}

/// True when `ancestor` is `descendant` or reachable from it.
pub fn is_ancestor(worktree: &Path, ancestor: &str, descendant: &str) -> Result<bool, Error> {
    let (arguments, output) = execute(
        worktree,
        [
            "merge-base",
            "--is-ancestor",
            "--end-of-options",
            ancestor,
            descendant,
        ],
    )?;

    match (output.success, output.code) {
        (true, _) => Ok(true),
        (false, Some(1)) => Ok(false),
        (false, _) => Err(failure(&arguments, &output)),
    }
}

/// Files with changes that are not committed, untracked ones included. Ignored files
/// are not counted: closing a task deletes them without asking.
pub fn uncommitted_files(worktree: &Path) -> Result<u32, Error> {
    let count = uncommitted_paths(worktree)?.len();

    Ok(u32::try_from(count).unwrap_or(u32::MAX))
}

/// Files with uncommitted changes that git tracks. Untracked files do not count: a branch
/// switch leaves them where they are.
pub fn tracked_changes(worktree: &Path) -> Result<u32, Error> {
    let (arguments, output) = execute(
        worktree,
        [
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--untracked-files=no",
        ],
    )?;
    if !output.success {
        return Err(failure(&arguments, &output));
    }

    let count = output
        .raw
        .split(|byte| *byte == 0)
        .filter(|entry| entry.len() > 3)
        .count();

    Ok(u32::try_from(count).unwrap_or(u32::MAX))
}

/// The paths behind [`uncommitted_files`], as git printed them.
pub fn uncommitted_paths(worktree: &Path) -> Result<HashSet<Vec<u8>>, Error> {
    let (arguments, output) = execute(
        worktree,
        [
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--untracked-files=all",
        ],
    )?;
    if !output.success {
        return Err(failure(&arguments, &output));
    }

    // Each entry is `XY path`.
    Ok(output
        .raw
        .split(|byte| *byte == 0)
        .filter(|entry| entry.len() > 3)
        .map(|entry| entry[3..].to_vec())
        .collect())
}

/// The sorted paths in `worktree` that git tracks, plus the untracked ones that are not
/// ignored. A tracked file removed from disk is left out. A list longer than `limit` is
/// cut, and the count says how many paths went.
pub fn worktree_files(worktree: &Path, limit: usize) -> Result<(Vec<String>, usize), Error> {
    let (arguments, output) = execute(
        worktree,
        [
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ],
    )?;
    if !output.success {
        return Err(failure(&arguments, &output));
    }

    let mut files = nul_separated_paths(&output.raw);
    files.sort_unstable();
    files.dedup();

    let (arguments, output) = execute(worktree, ["ls-files", "--deleted", "-z"])?;
    if !output.success {
        return Err(failure(&arguments, &output));
    }
    let deleted: HashSet<String> = nul_separated_paths(&output.raw).into_iter().collect();
    files.retain(|path| !deleted.contains(path));

    let omitted = files.len().saturating_sub(limit);
    files.truncate(limit);

    Ok((files, omitted))
}

fn nul_separated_paths(raw: &[u8]) -> Vec<String> {
    raw.split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect()
}

/// The project's local branches, newest commit first.
pub fn local_branches(root: &Path) -> Result<Vec<String>, Error> {
    let listed = run(
        root,
        [
            "for-each-ref",
            "--sort=-committerdate",
            "refs/heads",
            "--format=%(refname)",
        ],
    )?;

    Ok(listed
        .lines()
        .map(str::trim)
        .filter_map(|reference| reference.strip_prefix("refs/heads/"))
        .filter(|branch| !branch.is_empty())
        .map(str::to_owned)
        .collect())
}

/// The URL of the `origin` remote, as git would use it. `None` without that remote.
pub fn origin_url(root: &Path) -> Option<String> {
    run(root, ["remote", "get-url", "origin"])
        .ok()
        .filter(|url| !url.is_empty())
}

/// The tool behind the `pre-push` hook git runs in `worktree`: "husky", "lefthook", or
/// "pre-push" for any other executable hook. `None` without one.
pub fn pre_push_hook(worktree: &Path) -> Option<String> {
    let configured = run(
        worktree,
        ["config", "--type=path", "--get", "core.hooksPath"],
    )
    .ok()
    .filter(|path| !path.is_empty())
    .map(PathBuf::from);

    let folder = match configured {
        Some(path) if path.is_absolute() => path,
        // Hooks run from the top of the worktree.
        Some(path) => {
            PathBuf::from(run(worktree, ["rev-parse", "--show-toplevel"]).ok()?).join(path)
        }
        None => PathBuf::from(
            run(
                worktree,
                ["rev-parse", "--path-format=absolute", "--git-common-dir"],
            )
            .ok()?,
        )
        .join("hooks"),
    };

    let hook = folder.join("pre-push");
    // Git skips a hook that is not executable.
    if !crate::adapters::is_executable(&hook) {
        return None;
    }

    if folder
        .components()
        .any(|part| part.as_os_str() == OsStr::new(".husky"))
    {
        return Some("husky".to_owned());
    }

    let mut head = Vec::new();
    if let Ok(file) = std::fs::File::open(&hook)
        && let Err(error) = file.take(8192).read_to_end(&mut head)
    {
        log::debug!("cannot read {}: {error}", hook.display());
    }
    let head = String::from_utf8_lossy(&head).to_lowercase();

    let name = if head.contains("lefthook") {
        "lefthook"
    } else if head.contains("husky") {
        "husky"
    } else {
        "pre-push"
    };

    Some(name.to_owned())
}

/// How many lines of a failed push the error carries.
const PUSH_ERROR_LINES: usize = 40;

/// A `git` that talks to `origin` from `worktree`: no prompts, and the daemon's own ssh
/// agent when it has one.
fn remote_command(worktree: &Path) -> Result<Command, Error> {
    let mut command = Command::new(binary()?);
    command
        .arg("-C")
        .arg(worktree)
        .env("GIT_TERMINAL_PROMPT", "0");
    if let Some(socket) = std::env::var_os("SSH_AUTH_SOCK") {
        command.env("SSH_AUTH_SOCK", socket);
    }

    Ok(command)
}

/// Runs a push and returns what git and the hooks printed, or the last lines of it in an
/// error. The push is killed after `timeout`.
fn push(command: Command, timeout: Duration) -> Result<String, Error> {
    let captured = process::capture(command, None, timeout, true).map_err(|source| Error::Io {
        action: "run git push".to_owned(),
        source,
    })?;

    let output = String::from_utf8_lossy(&captured.stdout);
    let tail = process::last_lines(output.trim(), PUSH_ERROR_LINES);
    if captured.success() {
        return Ok(tail);
    }

    let what = if captured.status.is_none() {
        format!(
            "git push took longer than {} minutes",
            timeout.as_secs().div_ceil(60)
        )
    } else {
        "git push failed".to_owned()
    };

    Err(Error::Invalid(if tail.is_empty() {
        what
    } else {
        format!("{what}:\n{tail}")
    }))
}

/// Pushes exactly `commit` to `branch` on `origin`, as a fast-forward: a branch that
/// moved on elsewhere is an error. The repository's `pre-push` hook runs as usual. A
/// failure carries the last lines of what git and the hook printed; the push is killed
/// after `timeout`.
pub fn push_commit(
    worktree: &Path,
    commit: &str,
    branch: &str,
    timeout: Duration,
) -> Result<(), Error> {
    if branch.starts_with('-') {
        return Err(Error::Invalid(format!(
            "the branch {branch:?} must not start with \"-\""
        )));
    }
    if commit.len() < 40 || !commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(Error::Invalid(format!(
            "{commit:?} is not a full commit id"
        )));
    }

    let mut command = remote_command(worktree)?;
    command
        .args(["push", "--end-of-options", "origin"])
        .arg(format!("{commit}:refs/heads/{branch}"));
    push(command, timeout)?;

    Ok(())
}

/// Makes `origin/<branch>` the upstream of the local `branch`, so `git status` in the
/// worktree compares with it. Needs the remote-tracking branch, which a push updates.
pub fn track_origin(worktree: &Path, branch: &str) -> Result<(), Error> {
    run(
        worktree,
        [
            "branch",
            &format!("--set-upstream-to=origin/{branch}"),
            "--end-of-options",
            branch,
        ],
    )?;

    Ok(())
}

/// Whether the local `branch` tracks a remote branch of the same name. A branch cut
/// from `origin/<other>` tracks that one automatically, which is not a push.
pub fn tracks_own_name(root: &Path, branch: &str) -> Result<bool, Error> {
    let key = format!("branch.{branch}.merge");
    let (arguments, output) = execute(root, ["config", "--get", &key])?;

    match (output.success, output.code) {
        (true, _) => Ok(output.stdout.trim() == format!("refs/heads/{branch}")),
        (false, Some(1)) => Ok(false),
        (false, _) => Err(failure(&arguments, &output)),
    }
}

/// Renames the local branch `from` to `to`. Run in the worktree that has `from` checked
/// out, which follows the new name.
pub fn rename_branch(worktree: &Path, from: &str, to: &str) -> Result<(), Error> {
    run(worktree, ["branch", "-m", "--end-of-options", from, to])?;

    Ok(())
}

/// Deletes `branch` on `origin`. A branch that is not there is fine. The `pre-push` hook
/// is skipped: it has nothing to check for a deletion.
pub fn delete_remote_branch(worktree: &Path, branch: &str, timeout: Duration) -> Result<(), Error> {
    if branch.starts_with('-') {
        return Err(Error::Invalid(format!(
            "the branch {branch:?} must not start with \"-\""
        )));
    }

    let mut command = remote_command(worktree)?;
    command
        .args([
            "push",
            "--no-verify",
            "--delete",
            "--end-of-options",
            "origin",
        ])
        .arg(format!("refs/heads/{branch}"));

    match push(command, timeout) {
        Err(Error::Invalid(message)) if message.contains("remote ref does not exist") => Ok(()),
        other => other.map(|_| ()),
    }
}

/// How many commits `tip` has that `head` does not.
pub fn commits_not_in(root: &Path, tip: &str, head: &str) -> Result<u32, Error> {
    let range = format!("{head}..{tip}");
    let counted = run(root, ["rev-list", "--count", "--end-of-options", &range])?;

    counted
        .parse()
        .map_err(|_| Error::Invalid(format!("git counted {counted:?} commits")))
}

/// True when this repository has the remote-tracking branch `origin/<branch>`. Reads local
/// refs only.
pub fn origin_has_branch(root: &Path, branch: &str) -> Result<bool, Error> {
    let reference = format!("refs/remotes/origin/{branch}");
    let (arguments, output) = execute(root, ["show-ref", "--verify", "--quiet", &reference])?;

    match (output.success, output.code) {
        (true, _) => Ok(true),
        (false, Some(1)) => Ok(false),
        (false, _) => Err(failure(&arguments, &output)),
    }
}

/// Refuses a `name` that git does not accept as a branch name, or that git would read as
/// an option or expand (`@{-1}`).
pub fn check_branch_name(root: &Path, name: &str) -> Result<(), Error> {
    let invalid = || Error::Invalid(format!("{name:?} is not a valid branch name"));

    if name.starts_with('-') {
        return Err(invalid());
    }

    let (_, output) = execute(root, ["check-ref-format", "--branch", name])?;

    if output.success && output.stdout == name {
        Ok(())
    } else {
        Err(invalid())
    }
}

/// The branch checked out in `root`; `None` on a detached HEAD.
pub fn current_branch(root: &Path) -> Result<Option<String>, Error> {
    let branch = run(root, ["branch", "--show-current"])?;

    Ok((!branch.is_empty()).then_some(branch))
}

/// The branches of `origin` that this repository knows, newest commit first.
pub fn origin_branches(root: &Path) -> Result<Vec<String>, Error> {
    let listed = run(
        root,
        [
            "for-each-ref",
            "--sort=-committerdate",
            "refs/remotes/origin",
            "--format=%(refname)",
        ],
    )?;

    Ok(listed
        .lines()
        .map(str::trim)
        .filter_map(|reference| reference.strip_prefix("refs/remotes/origin/"))
        .filter(|branch| !branch.is_empty() && *branch != "HEAD")
        .map(str::to_owned)
        .collect())
}

/// Each branch that a worktree has checked out, with the path of that worktree. The
/// project folder is one of the worktrees.
pub fn worktree_branches(root: &Path) -> Result<HashMap<String, PathBuf>, Error> {
    let listed = run(root, ["worktree", "list", "--porcelain"])?;

    let mut branches = HashMap::new();
    let mut path: Option<PathBuf> = None;
    for line in listed.lines() {
        if let Some(worktree) = line.strip_prefix("worktree ") {
            path = Some(PathBuf::from(worktree));
        } else if let Some(branch) = line.strip_prefix("branch refs/heads/")
            && let Some(path) = &path
        {
            branches.insert(branch.to_owned(), path.clone());
        }
    }

    Ok(branches)
}

/// Checks out the existing local `branch` in a new worktree at `path`.
pub fn worktree_add_existing(root: &Path, branch: &str, path: &Path) -> Result<(), Error> {
    let arguments = [
        OsStr::new("worktree"),
        OsStr::new("add"),
        OsStr::new("--end-of-options"),
        path.as_os_str(),
        OsStr::new(branch),
    ];
    run(root, arguments)?;

    Ok(())
}

/// Makes the local `branch` from `origin/<branch>`, tracking it, in a new worktree at `path`.
pub fn worktree_add_tracking(root: &Path, branch: &str, path: &Path) -> Result<(), Error> {
    let remote = format!("origin/{branch}");
    let arguments = [
        OsStr::new("worktree"),
        OsStr::new("add"),
        OsStr::new("--track"),
        OsStr::new("-b"),
        OsStr::new(branch),
        OsStr::new("--end-of-options"),
        path.as_os_str(),
        OsStr::new(&remote),
    ];
    run(root, arguments)?;

    Ok(())
}

/// Checks out the existing local `branch` in `root`.
pub fn switch_branch(root: &Path, branch: &str) -> Result<(), Error> {
    if branch.starts_with('-') {
        return Err(Error::Invalid(format!(
            "the branch {branch:?} must not start with \"-\""
        )));
    }

    run(root, ["switch", "--end-of-options", branch])?;

    Ok(())
}

/// Forgets worktrees whose folder is gone.
pub fn worktree_prune(root: &Path) -> Result<(), Error> {
    run(root, ["worktree", "prune"])?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_that_are_not_utf8_stay_separate_entries() {
        let mut files = HashMap::new();
        files.insert(vec![b'a', 0xff], (1, 0));
        files.insert(vec![b'a', 0xfe], (2, 0));
        files.insert(b"a.txt".to_vec(), (3, 0));

        let listed = listed_files(files);

        assert_eq!(listed.len(), 3);
        assert_eq!(listed[0].path, PathBuf::from("a.txt"));
        assert_eq!(listed[1].path, PathBuf::from("a\u{fffd}"));
    }

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let folder =
                std::env::temp_dir().join(format!("swarm-git-unit-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&folder).expect("folder");

            Self(folder.canonicalize().expect("real path"))
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    fn make_fifo(path: &Path) {
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).expect("name");

        // SAFETY: `name` is a valid NUL-terminated path.
        let made = unsafe { libc::mkfifo(name.as_ptr(), 0o600) };
        assert_eq!(made, 0, "mkfifo failed");
    }

    /// Runs `work` on a thread, so a call that blocks forever fails the test.
    fn within_seconds<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || sender.send(work()).ok());

        receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("the call blocked")
    }

    #[test]
    fn a_fifo_swapped_in_after_the_check_is_not_waited_for() {
        let folder = Folder::new("fifo");
        let fifo = folder.0.join("pipe");
        make_fifo(&fifo);

        let opened = within_seconds(move || open_regular(&fifo).is_some());

        assert!(!opened);
    }

    #[test]
    fn a_link_swapped_in_after_the_check_is_not_followed() {
        let folder = Folder::new("link");
        std::fs::write(folder.0.join("real"), "x\n").expect("file");
        std::os::unix::fs::symlink(folder.0.join("real"), folder.0.join("link")).expect("link");

        assert!(open_regular(&folder.0.join("link")).is_none());
        assert!(open_regular(&folder.0.join("real")).is_some());
        assert!(open_regular(&folder.0).is_none(), "a folder is no file");
    }

    fn numbered(count: usize) -> String {
        use std::fmt::Write as _;

        let mut text = String::new();
        for number in 0..count {
            writeln!(text, "line {number}").expect("a string grows");
        }

        text
    }

    #[test]
    fn a_folded_file_spends_a_file_of_the_budget_and_no_lines() {
        let folder = Folder::new("budget");
        let root = folder.0.as_path();
        let identity = ["-c", "user.name=Test", "-c", "user.email=test@example.com"];
        run(root, ["init", "-q"]).expect("init");
        std::fs::write(root.join("big.txt"), "one\n").expect("file");
        run(root, ["add", "big.txt"]).expect("add");
        run(
            root,
            identity.into_iter().chain(["commit", "-q", "-m", "first"]),
        )
        .expect("commit");

        std::fs::write(root.join("Cargo.lock"), numbered(600)).expect("lock");
        std::fs::write(root.join("big.txt"), numbered(700)).expect("tracked large");
        std::fs::write(root.join("huge.txt"), numbered(800)).expect("untracked large");
        std::fs::write(root.join("z.txt"), numbered(5)).expect("small");
        let read = || {
            let mut budget = DiffBudget {
                files: 10,
                lines: 10,
                per_file: DIFF_LINES_PER_FILE,
            };
            let files = worktree_diff(root, "HEAD", "HEAD", DiffScope::WorkingTree, &mut budget)
                .expect("diff");

            (files, budget)
        };

        let (files, budget) = read();

        let names: Vec<_> = files.iter().map(|file| file.diff.path.clone()).collect();
        assert_eq!(
            names,
            ["Cargo.lock", "big.txt", "huge.txt", "z.txt"].map(PathBuf::from)
        );
        let folds: Vec<_> = files.iter().map(|file| file.diff.fold).collect();
        assert_eq!(
            folds,
            [Some(Fold::Lock), Some(Fold::Large), Some(Fold::Large), None]
        );
        for folded in &files[..3] {
            assert!(folded.diff.hunks.is_empty() && !folded.diff.truncated);
        }
        let small = &files[3].diff;
        assert!(!small.truncated);
        assert_eq!(
            small
                .hunks
                .iter()
                .map(|hunk| hunk.lines.len())
                .sum::<usize>(),
            5
        );
        assert_eq!((budget.files, budget.lines), (6, 5));

        let (plain, budget) = unfolded(read);

        assert!(
            plain[3].diff.truncated,
            "the unfolded files used the lines up"
        );
        assert_eq!((budget.files, budget.lines), (6, 0));
    }

    #[test]
    fn attributes_come_from_the_commit_or_else_from_the_worktree() {
        let folder = Folder::new("attributes");
        let root = folder.0.as_path();
        run(root, ["init", "-q"]).expect("init");
        std::fs::write(root.join(".gitattributes"), "made.txt linguist-generated\n").expect("file");
        run(root, ["add", ".gitattributes"]).expect("add");
        run(
            root,
            [
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-q",
                "-m",
                "first",
            ],
        )
        .expect("commit");
        std::fs::write(
            root.join(".gitattributes"),
            "other.txt linguist-generated\n",
        )
        .expect("file");
        let paths: [&[u8]; 2] = [b"made.txt", b"other.txt"];

        let from_commit = folds::marked(root, Some("HEAD"), &paths).expect("commit");
        let from_worktree = folds::marked(root, None, &paths).expect("worktree");
        let unusable = folds::marked(root, Some("no-such-commit"), &paths).expect("fallback");

        assert_eq!(
            from_commit,
            HashMap::from([(b"made.txt".to_vec(), Fold::Generated)])
        );
        assert_eq!(
            from_worktree,
            HashMap::from([(b"other.txt".to_vec(), Fold::Generated)])
        );
        assert_eq!(
            unusable, from_worktree,
            "a git without --source reads the worktree"
        );
    }

    #[test]
    fn the_attributes_of_many_paths_are_read_in_one_call_without_blocking() {
        let folder = Folder::new("many-attributes");
        run(&folder.0, ["init", "-q"]).expect("init");
        std::fs::write(
            folder.0.join(".gitattributes"),
            "*.gen linguist-generated\n",
        )
        .expect("file");
        let root = folder.0.clone();

        let found = within_seconds(move || {
            let paths: Vec<String> = (0..20_000)
                .map(|number| {
                    let ending = if number % 2 == 0 { "gen" } else { "txt" };

                    format!("folder/{number:05}-{}.{ending}", "x".repeat(80))
                })
                .collect();
            let paths: Vec<&[u8]> = paths.iter().map(String::as_bytes).collect();

            folds::marked(&root, None, &paths).expect("attributes")
        });

        assert_eq!(found.len(), 10_000);
        assert!(found.values().all(|fold| *fold == Fold::Generated));
    }

    fn repository_with_files(name: &str) -> Folder {
        let folder = Folder::new(name);
        let root = folder.0.as_path();
        let identity = ["-c", "user.name=Test", "-c", "user.email=test@example.com"];
        run(root, ["init", "-q"]).expect("init");
        std::fs::create_dir(root.join("src")).expect("folder");
        std::fs::write(root.join(".gitignore"), "target/\n").expect("ignore");
        std::fs::write(root.join("src/b.rs"), "b\n").expect("tracked");
        std::fs::write(root.join("a.txt"), "a\n").expect("tracked");
        std::fs::write(root.join("gone.txt"), "gone\n").expect("tracked");
        run(root, ["add", "."]).expect("add");
        run(
            root,
            identity.into_iter().chain(["commit", "-q", "-m", "first"]),
        )
        .expect("commit");

        std::fs::remove_file(root.join("gone.txt")).expect("remove");
        std::fs::create_dir(root.join("target")).expect("folder");
        std::fs::write(root.join("target/out.bin"), "x").expect("ignored");
        std::fs::write(root.join("new.txt"), "new\n").expect("untracked");

        folder
    }

    #[test]
    fn worktree_files_lists_tracked_and_untracked_files_sorted() {
        let folder = repository_with_files("files-listed");

        let (files, omitted) = worktree_files(&folder.0, 100).expect("files");

        assert_eq!(files, [".gitignore", "a.txt", "new.txt", "src/b.rs"]);
        assert_eq!(omitted, 0);
    }

    #[test]
    fn worktree_files_keeps_paths_with_spaces_and_newlines_and_drops_deleted_ones() {
        let folder = repository_with_files("files-odd-names");
        std::fs::write(folder.0.join("two words.txt"), "x").expect("untracked");
        std::fs::write(folder.0.join("line\nbreak.txt"), "x").expect("untracked");

        let (files, _) = worktree_files(&folder.0, 100).expect("files");

        assert_eq!(
            files,
            [
                ".gitignore",
                "a.txt",
                "line\nbreak.txt",
                "new.txt",
                "src/b.rs",
                "two words.txt"
            ]
        );
    }

    #[test]
    fn worktree_files_counts_the_paths_it_cuts() {
        let folder = repository_with_files("files-cut");

        let (files, omitted) = worktree_files(&folder.0, 3).expect("files");

        assert_eq!(files.len(), 3);
        assert_eq!(omitted, 1);
    }

    #[test]
    fn a_fifo_has_no_lines() {
        let folder = Folder::new("lines");
        make_fifo(&folder.0.join("pipe"));
        let worktree = folder.0.clone();

        let lines = within_seconds(move || working_file_lines(&worktree, Path::new("pipe")));

        assert_eq!(lines, None);
    }

    /// Commits `before`, then lets `change` edit the worktree and commits that.
    fn changes_of(
        name: &str,
        before: &[(&str, &[u8])],
        change: impl FnOnce(&Path),
    ) -> Vec<ChangedLines> {
        let folder = Folder::new(name);
        let root = folder.0.as_path();
        let identity = ["-c", "user.name=Test", "-c", "user.email=test@example.com"];
        run(root, ["init", "-q"]).expect("init");
        for (path, content) in before {
            std::fs::write(root.join(path), content).expect("file");
        }
        run(root, ["add", "."]).expect("add");
        run(
            root,
            identity.into_iter().chain(["commit", "-q", "-m", "first"]),
        )
        .expect("commit");
        let base = commit_of(root, "HEAD").expect("base");

        change(root);
        run(root, ["add", "-A"]).expect("add");
        run(
            root,
            identity.into_iter().chain(["commit", "-q", "-m", "second"]),
        )
        .expect("commit");
        let tip = commit_of(root, "HEAD").expect("tip");

        changed_files(root, &base, &tip).expect("changes")
    }

    fn edit(path: &'static str, content: &'static str) -> impl FnOnce(&Path) {
        move |root| std::fs::write(root.join(path), content).expect("file")
    }

    #[test]
    fn added_lines_are_ranges_of_the_new_side() {
        let files = changes_of(
            "story-added",
            &[("a.txt", b"1\n2\n3\n")],
            edit("a.txt", "1\n2\nx\ny\n3\n"),
        );

        assert_eq!(files[0].added, [(3, 4)]);
        assert!(files[0].deletions.is_empty());
        assert!(!files[0].whole_only);
    }

    #[test]
    fn replaced_lines_need_no_deletion_anchor() {
        let files = changes_of(
            "story-replaced",
            &[("a.txt", b"1\n2\n3\n")],
            edit("a.txt", "1\nB\n3\n"),
        );

        assert_eq!(files[0].added, [(2, 2)]);
        assert!(files[0].deletions.is_empty());
    }

    #[test]
    fn a_deletion_in_the_middle_anchors_on_the_line_after() {
        let files = changes_of(
            "story-middle",
            &[("a.txt", b"1\n2\n3\n4\n")],
            edit("a.txt", "1\n3\n4\n"),
        );

        assert!(files[0].added.is_empty());
        assert_eq!(files[0].deletions, [2]);
    }

    #[test]
    fn a_deletion_at_the_start_anchors_on_line_one() {
        let files = changes_of(
            "story-start",
            &[("a.txt", b"1\n2\n3\n")],
            edit("a.txt", "2\n3\n"),
        );

        assert_eq!(files[0].deletions, [1]);
    }

    #[test]
    fn a_deletion_at_the_end_anchors_on_the_last_line() {
        let files = changes_of(
            "story-end",
            &[("a.txt", b"1\n2\n3\n")],
            edit("a.txt", "1\n2\n"),
        );

        assert_eq!(files[0].deletions, [2]);
    }

    #[test]
    fn a_deleted_file_can_only_be_covered_whole() {
        let files = changes_of("story-deleted", &[("a.txt", b"1\n")], |root| {
            std::fs::remove_file(root.join("a.txt")).expect("remove");
        });

        assert_eq!(files[0].change, FileChange::Deleted);
        assert!(files[0].whole_only);
    }

    #[test]
    fn a_binary_file_can_only_be_covered_whole() {
        let files = changes_of("story-binary", &[("a.bin", b"\0\x01")], |root| {
            std::fs::write(root.join("a.bin"), b"\0\x02\x03").expect("file");
        });

        assert!(files[0].whole_only);
        assert!(files[0].added.is_empty());
    }

    #[test]
    fn a_mode_change_can_only_be_covered_whole() {
        use std::os::unix::fs::PermissionsExt as _;

        let files = changes_of("story-mode", &[("a.sh", b"1\n")], |root| {
            std::fs::set_permissions(root.join("a.sh"), std::fs::Permissions::from_mode(0o755))
                .expect("mode");
        });

        assert_eq!(files[0].change, FileChange::Modified);
        assert!(files[0].whole_only);
    }

    #[test]
    fn a_submodule_change_can_only_be_covered_whole() {
        let folder = Folder::new("story-gitlink");
        let root = folder.0.as_path();
        let identity = ["-c", "user.name=Test", "-c", "user.email=test@example.com"];
        run(root, ["init", "-q"]).expect("init");
        std::fs::write(root.join("a.txt"), "1\n").expect("file");
        run(root, ["add", "."]).expect("add");
        run(
            root,
            identity.into_iter().chain(["commit", "-q", "-m", "first"]),
        )
        .expect("commit");
        let base = commit_of(root, "HEAD").expect("base");
        let cacheinfo = format!("160000,{base},vendor/lib");
        run(
            root,
            ["update-index", "--add", "--cacheinfo", cacheinfo.as_str()],
        )
        .expect("gitlink");
        run(
            root,
            identity.into_iter().chain(["commit", "-q", "-m", "second"]),
        )
        .expect("commit");
        let tip = commit_of(root, "HEAD").expect("tip");

        let files = changed_files(root, &base, &tip).expect("changes");

        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "vendor/lib");
        assert!(files[0].whole_only);
    }

    #[test]
    fn a_symlink_turned_into_a_file_is_one_changed_path() {
        let files = changes_of("story-symlink", &[("a.txt", b"1\n2\n")], |root| {
            std::fs::remove_file(root.join("a.txt")).expect("remove");
            std::os::unix::fs::symlink("b", root.join("a.txt")).expect("link");
        });

        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "a.txt");
        assert_eq!(files[0].change, FileChange::Modified);
    }

    #[test]
    fn a_path_with_spaces_and_quotes_is_found() {
        let files = changes_of(
            "story-quotes",
            &[("a \"b\" c.txt", b"1\n")],
            edit("a \"b\" c.txt", "1\n2\n"),
        );

        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "a \"b\" c.txt");
        assert_eq!(files[0].added, [(2, 2)]);
    }

    #[test]
    fn a_new_file_adds_all_its_lines() {
        let files = changes_of("story-new", &[("a.txt", b"1\n")], edit("b.txt", "1\n2\n"));

        assert_eq!(files[0].change, FileChange::Added);
        assert_eq!(files[0].added, [(1, 2)]);
        assert!(!files[0].whole_only);
    }

    #[test]
    fn a_file_emptied_to_no_lines_can_only_be_covered_whole() {
        let files = changes_of("story-emptied", &[("a.txt", b"1\n2\n")], edit("a.txt", ""));

        assert!(files[0].whole_only);
        assert!(files[0].deletions.is_empty());
    }

    #[test]
    fn blob_shape_counts_lines_and_spots_binary_files() {
        let folder = Folder::new("blob-shape");
        let root = folder.0.as_path();
        let identity = ["-c", "user.name=Test", "-c", "user.email=test@example.com"];
        run(root, ["init", "-q"]).expect("init");
        std::fs::create_dir(root.join("dir")).expect("folder");
        std::fs::write(root.join("dir/a.txt"), "1\n2").expect("file");
        std::fs::write(root.join("b.bin"), b"\0").expect("file");
        run(root, ["add", "."]).expect("add");
        run(
            root,
            identity.into_iter().chain(["commit", "-q", "-m", "first"]),
        )
        .expect("commit");

        let text = blob_shape(root, "HEAD", "dir/a.txt").expect("shape");
        let binary = blob_shape(root, "HEAD", "b.bin").expect("shape");
        let tree = blob_shape(root, "HEAD", "dir").expect("shape");
        let missing = blob_shape(root, "HEAD", "none").expect("shape");

        assert_eq!(
            text,
            Some(BlobShape {
                lines: 2,
                binary: false
            })
        );
        assert_eq!(binary.map(|shape| shape.binary), Some(true));
        assert_eq!((tree, missing), (None, None));
    }
}
