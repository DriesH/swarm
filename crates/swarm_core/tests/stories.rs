//! Review stories: the check against the Merged diff of a task, and what is kept.

#![expect(clippy::expect_used, reason = "test helpers panic on failure")]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use swarm_core::store::Store;
use swarm_core::{Projects, StoryPosted};
use swarm_protocol::{
    AgentId, CreateTask, DiffHunk, DiffLineKind, FileChange, NotInStory, ReviewSource,
    StoryStepCode, StoryView, TaskBranch, TaskInfo,
};

static NEXT_FOLDER: AtomicU32 = AtomicU32::new(0);

struct Repo {
    root: PathBuf,
}

impl Repo {
    fn new() -> Self {
        let number = NEXT_FOLDER.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("swarm-story-it-{}-{number}", std::process::id()));
        std::fs::create_dir_all(root.join(".swarm")).expect("folders");
        let root = root.canonicalize().expect("real path");
        std::fs::write(root.join(".swarm/config.toml"), "").expect("config");
        std::fs::write(root.join("README.md"), "hello\n").expect("readme");

        let repo = Self { root };
        git_in(&repo.root, &["init", "-q"]);
        git_in(&repo.root, &["add", "README.md"]);
        git_in(&repo.root, &["commit", "-q", "-m", "first"]);

        repo
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.root).ok();
    }
}

fn git_in(folder: &Path, arguments: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(folder)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
        .args(arguments)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

struct Setup {
    _repo: Repo,
    projects: Projects,
    task: TaskInfo,
}

fn setup() -> Setup {
    setup_with(&[])
}

/// A setup whose base branch already holds `files`.
fn setup_with(files: &[(&str, &str)]) -> Setup {
    let repo = Repo::new();
    for (path, content) in files {
        let full = repo.root.join(path);
        std::fs::create_dir_all(full.parent().expect("parent")).expect("folder");
        std::fs::write(full, content).expect("write");
        git_in(&repo.root, &["add", path]);
    }
    if !files.is_empty() {
        git_in(&repo.root, &["commit", "-q", "-m", "base files"]);
    }
    let store = std::sync::Arc::new(std::sync::Mutex::new(
        Store::open_in_memory().expect("store"),
    ));
    let projects = Projects::new(store);
    let project = projects.add(&repo.root).expect("add");
    let task = projects
        .create_task(
            &CreateTask {
                project: project.id,
                name: "Login".to_owned(),
                branch: TaskBranch::New {
                    name: None,
                    from: None,
                },
                run_setup: false,
                orchestrator: None,
                first_message: None,
            },
            "swarm/",
        )
        .expect("task")
        .task;

    Setup {
        _repo: repo,
        projects,
        task,
    }
}

impl Setup {
    fn commit_file(&self, path: &str, content: &str) {
        let full = self.task.worktree.join(path);
        std::fs::create_dir_all(full.parent().expect("parent")).expect("folder");
        std::fs::write(full, content).expect("write");

        git_in(&self.task.worktree, &["add", "-A"]);
        git_in(&self.task.worktree, &["commit", "-q", "-m", "work"]);
    }

    fn post(&self, json: &str) -> StoryPosted {
        self.projects
            .post_story(self.task.id, AgentId(1), json)
            .expect("post")
    }
}

/// A story with one step that holds `code`.
fn story_json(code: &serde_json::Value) -> String {
    serde_json::json!({
        "title": "Work",
        "overview": "What the work does.",
        "lanes": [{ "id": "app", "label": "App" }],
        "flows": [{
            "id": "flow",
            "title": "A flow",
            "summary": "What happens.",
            "steps": [{
                "id": "step",
                "title": "A step",
                "lane": "app",
                "what": "Something happens.",
                "code": code
            }]
        }]
    })
    .to_string()
}

#[test]
fn a_story_that_covers_the_diff_is_kept_with_the_merged_fingerprint() {
    let setup = setup();
    setup.commit_file("src/a.rs", "one\ntwo\nthree\n");
    let json = story_json(&serde_json::json!([{ "path": "src/a.rs", "lines": [1, 3] }]));

    let posted = setup.post(&json);

    let head = git_in(&setup.task.worktree, &["rev-parse", "HEAD"]);
    assert_eq!(
        posted,
        StoryPosted::Kept {
            commit: head.clone()
        }
    );
    let stored = setup
        .projects
        .story(setup.task.id)
        .expect("read")
        .expect("story");
    let diff = setup
        .projects
        .task_diff(setup.task.id, ReviewSource::Merged)
        .expect("diff");
    assert_eq!(stored.commit, head);
    assert_eq!(stored.fingerprint, diff.fingerprint);
    assert_eq!(stored.json, json);
}

#[test]
fn a_story_with_an_uncovered_line_is_refused_and_nothing_is_kept() {
    let setup = setup();
    setup.commit_file("src/a.rs", "one\ntwo\nthree\n");
    let json = story_json(&serde_json::json!([{ "path": "src/a.rs", "lines": [1, 2] }]));

    let posted = setup.post(&json);

    assert_eq!(
        posted,
        StoryPosted::Refused(vec!["uncovered: src/a.rs 3".to_owned()])
    );
    assert_eq!(setup.projects.story(setup.task.id).expect("read"), None);
}

#[test]
fn a_story_that_is_not_json_is_refused() {
    let setup = setup();
    setup.commit_file("src/a.rs", "one\n");

    let StoryPosted::Refused(problems) = setup.post("{") else {
        panic!("kept a bad story");
    };

    assert!(problems[0].starts_with("invalid story: "), "{problems:?}");
}

#[test]
fn a_task_without_changes_has_no_story() {
    let setup = setup();

    assert_eq!(
        setup.post(&story_json(&serde_json::json!([{ "path": "README.md" }]))),
        StoryPosted::Refused(vec!["no changes: the Merged diff is empty".to_owned()])
    );
}

#[test]
fn a_new_post_replaces_the_old_story() {
    let setup = setup();
    setup.commit_file("src/a.rs", "one\n");
    setup.post(&story_json(&serde_json::json!([{ "path": "src/a.rs" }])));
    setup.commit_file("src/a.rs", "one\ntwo\n");
    let json = story_json(&serde_json::json!([{ "path": "src/a.rs", "lines": [1, 2] }]));

    setup.post(&json);

    let stored = setup
        .projects
        .story(setup.task.id)
        .expect("read")
        .expect("story");
    assert_eq!(stored.json, json);
    assert_eq!(
        stored.commit,
        git_in(&setup.task.worktree, &["rev-parse", "HEAD"])
    );
}

#[test]
fn changes_that_are_not_committed_are_ignored() {
    let setup = setup();
    setup.commit_file("src/a.rs", "one\n");
    std::fs::write(setup.task.worktree.join("src/a.rs"), "one\ntwo\n").expect("edit");
    std::fs::write(setup.task.worktree.join("untracked.rs"), "x\n").expect("untracked");

    let posted = setup.post(&story_json(
        &serde_json::json!([{ "path": "src/a.rs", "lines": [1, 1] }]),
    ));

    assert!(matches!(posted, StoryPosted::Kept { .. }), "{posted:?}");
}

fn numbered(prefix: &str, range: std::ops::RangeInclusive<u32>) -> Vec<String> {
    range.map(|number| format!("{prefix}{number}")).collect()
}

/// 30 lines, `l1` to `l30`.
fn base_text() -> String {
    format!("{}\n", numbered("l", 1..=30).join("\n"))
}

/// `l3` is deleted, `l25` becomes `X25` and `l30` is deleted: 28 lines.
fn edited_text() -> String {
    let lines: Vec<String> = numbered("l", 1..=29)
        .into_iter()
        .filter(|line| line != "l3")
        .map(|line| {
            if line == "l25" {
                "X25".to_owned()
            } else {
                line
            }
        })
        .collect();

    format!("{}\n", lines.join("\n"))
}

/// A story with the step `all` for the whole of `src/a.rs`, and the step `part` for `code`.
fn two_step_story(code: &serde_json::Value) -> String {
    serde_json::json!({
        "title": "Work",
        "overview": "What the work does.",
        "lanes": [{ "id": "app", "label": "App" }],
        "flows": [{
            "id": "flow",
            "title": "A flow",
            "summary": "What happens.",
            "steps": [
                {
                    "id": "all", "title": "All", "lane": "app", "what": "All of it.",
                    "code": [{ "path": "src/a.rs" }]
                },
                {
                    "id": "part", "title": "Part", "lane": "app", "what": "Some of it.",
                    "code": code
                }
            ]
        }]
    })
    .to_string()
}

fn edited_setup() -> Setup {
    let setup = setup_with(&[("src/a.rs", &base_text())]);
    setup.commit_file("src/a.rs", &edited_text());

    setup
}

/// Walks the hunk the usual way: each row with its old and new line number.
fn walk(hunk: &DiffHunk) -> Vec<(DiffLineKind, Option<u32>, Option<u32>, String)> {
    let (mut old, mut new) = (hunk.old_start, hunk.new_start);
    let mut rows = Vec::new();

    for line in &hunk.lines {
        let row = match line.kind {
            DiffLineKind::Context => {
                let row = (line.kind, Some(old), Some(new), line.text.clone());
                old += 1;
                new += 1;
                row
            }
            DiffLineKind::Added => {
                new += 1;
                (line.kind, None, Some(new - 1), line.text.clone())
            }
            DiffLineKind::Deleted => {
                old += 1;
                (line.kind, Some(old - 1), None, line.text.clone())
            }
            DiffLineKind::NoNewline => (line.kind, None, None, String::new()),
        };
        rows.push(row);
    }

    rows
}

fn step<'a>(view: &'a StoryView, id: &str) -> &'a StoryStepCode {
    view.steps
        .iter()
        .find(|step| step.id == id)
        .expect("step in view")
}

fn part_view(setup: &Setup, first: u32, last: u32) -> StoryView {
    let json = two_step_story(&serde_json::json!([{ "path": "src/a.rs", "lines": [first, last] }]));
    assert!(matches!(setup.post(&json), StoryPosted::Kept { .. }));

    setup
        .projects
        .story_view(setup.task.id)
        .expect("view")
        .expect("story")
}

#[test]
fn a_task_without_a_story_has_no_view() {
    let setup = setup();

    assert_eq!(
        setup.projects.story_view(setup.task.id).expect("view"),
        None
    );
}

#[test]
fn a_range_block_holds_the_rows_with_the_deleted_line_between_them() {
    let setup = edited_setup();

    let view = part_view(&setup, 2, 4);

    let block = &step(&view, "part").blocks[0];
    assert_eq!(block.hunks.len(), 1);
    let hunk = &block.hunks[0];
    assert_eq!((hunk.old_start, hunk.old_lines), (2, 4));
    assert_eq!((hunk.new_start, hunk.new_lines), (2, 3));
    assert_eq!(
        walk(hunk),
        vec![
            (DiffLineKind::Context, Some(2), Some(2), "l2".to_owned()),
            (DiffLineKind::Deleted, Some(3), None, "l3".to_owned()),
            (DiffLineKind::Context, Some(4), Some(3), "l4".to_owned()),
            (DiffLineKind::Context, Some(5), Some(4), "l5".to_owned()),
        ]
    );
}

#[test]
fn a_deleted_run_right_before_the_first_line_is_included() {
    let setup = edited_setup();

    let view = part_view(&setup, 3, 4);

    let hunk = &step(&view, "part").blocks[0].hunks[0];
    assert_eq!((hunk.old_start, hunk.new_start), (3, 3));
    assert_eq!(hunk.lines[0].kind, DiffLineKind::Deleted);
    assert_eq!(hunk.lines.len(), 3);
}

#[test]
fn a_deleted_run_after_the_last_line_is_not_included() {
    let setup = edited_setup();

    let view = part_view(&setup, 1, 2);

    let hunk = &step(&view, "part").blocks[0].hunks[0];
    assert_eq!(hunk.lines.len(), 2);
    assert!(
        hunk.lines
            .iter()
            .all(|line| line.kind == DiffLineKind::Context)
    );
}

#[test]
fn unchanged_lines_between_hunks_come_from_the_file_with_shifted_old_numbers() {
    let setup = edited_setup();

    let view = part_view(&setup, 10, 12);

    let hunk = &step(&view, "part").blocks[0].hunks[0];
    assert_eq!(
        walk(hunk),
        vec![
            (DiffLineKind::Context, Some(11), Some(10), "l11".to_owned()),
            (DiffLineKind::Context, Some(12), Some(11), "l12".to_owned()),
            (DiffLineKind::Context, Some(13), Some(12), "l13".to_owned()),
        ]
    );
}

#[test]
fn a_range_at_the_end_of_the_file_includes_the_trailing_deleted_rows() {
    let setup = edited_setup();

    let view = part_view(&setup, 27, 28);

    let rows = walk(&step(&view, "part").blocks[0].hunks[0]);
    assert_eq!(
        rows.last().expect("row"),
        &(DiffLineKind::Deleted, Some(30), None, "l30".to_owned())
    );
    assert_eq!(rows.len(), 3);
}

#[test]
fn a_range_before_the_end_of_the_file_leaves_the_trailing_deleted_rows_out() {
    let setup = edited_setup();

    let view = part_view(&setup, 26, 27);

    let rows = walk(&step(&view, "part").blocks[0].hunks[0]);
    assert!(rows.iter().all(|row| row.0 != DiffLineKind::Deleted));
}

#[test]
fn a_replaced_line_shows_its_deleted_and_added_rows() {
    let setup = edited_setup();

    let view = part_view(&setup, 24, 24);

    let rows = walk(&step(&view, "part").blocks[0].hunks[0]);
    assert_eq!(
        rows,
        vec![
            (DiffLineKind::Deleted, Some(25), None, "l25".to_owned()),
            (DiffLineKind::Added, None, Some(24), "X25".to_owned()),
        ]
    );
}

#[test]
fn a_whole_file_ref_holds_the_hunks_of_the_file() {
    let setup = edited_setup();

    let view = part_view(&setup, 1, 28);

    let all = &step(&view, "all").blocks[0];
    assert_eq!(all.change, Some(FileChange::Modified));
    assert_eq!(all.lines, None);
    assert_eq!(all.hunks.len(), 2);
    assert!(!all.truncated);
}

#[test]
fn a_step_over_untouched_lines_is_unchanged() {
    let setup = edited_setup();

    let view = part_view(&setup, 10, 12);

    assert!(step(&view, "all").changed);
    assert!(!step(&view, "part").changed);
}

#[test]
fn the_digest_is_stable_and_changes_with_the_code_of_the_step() {
    let setup = edited_setup();
    let first = part_view(&setup, 10, 12);
    let again = part_view(&setup, 10, 12);
    let elsewhere = part_view(&setup, 20, 22);
    assert_eq!(step(&first, "part").digest, step(&again, "part").digest);
    assert_ne!(step(&first, "part").digest, step(&elsewhere, "part").digest);

    let changed = edited_text().replace("l12\n", "Y12\n");
    setup.commit_file("src/a.rs", &changed);
    let after = part_view(&setup, 10, 12);

    assert_ne!(step(&first, "part").digest, step(&after, "part").digest);
    assert_ne!(step(&first, "all").digest, step(&after, "all").digest);
}

#[test]
fn a_new_post_keeps_the_marks_of_the_task() {
    let setup = edited_setup();
    let view = part_view(&setup, 10, 12);
    let digest = step(&view, "part").digest;
    setup
        .projects
        .set_story_mark(setup.task.id, "part", digest, true)
        .expect("mark");

    let again = part_view(&setup, 10, 12);

    assert_eq!(again.marks.len(), 1);
    assert_eq!(
        (again.marks[0].step.as_str(), again.marks[0].digest),
        ("part", digest)
    );
}

/// A story whose steps are `(id, code)`; `lane` and the texts are fixed.
fn steps_story(steps: &[(&str, serde_json::Value)]) -> String {
    let steps: Vec<serde_json::Value> = steps
        .iter()
        .map(|(id, code)| {
            serde_json::json!({
                "id": id, "title": id, "lane": "app", "what": "Something happens.",
                "code": code
            })
        })
        .collect();

    serde_json::json!({
        "title": "Work",
        "overview": "What the work does.",
        "lanes": [{ "id": "app", "label": "App" }],
        "flows": [{ "id": "flow", "title": "A flow", "summary": "What happens.", "steps": steps }]
    })
    .to_string()
}

fn view_of(setup: &Setup, json: &str) -> StoryView {
    assert!(matches!(setup.post(json), StoryPosted::Kept { .. }));

    setup
        .projects
        .story_view(setup.task.id)
        .expect("view")
        .expect("story")
}

fn lines_text(count: u32) -> String {
    format!("{}\n", numbered("n", 1..=count).join("\n"))
}

#[test]
fn a_range_past_line_5000_of_a_new_file_shows_added_rows() {
    let setup = setup();
    setup.commit_file("big.txt", &lines_text(6000));

    let json = steps_story(&[
        (
            "rest",
            serde_json::json!([
                { "path": "big.txt", "lines": [1, 5499] },
                { "path": "big.txt", "lines": [5503, 6000] }
            ]),
        ),
        (
            "big",
            serde_json::json!([{ "path": "big.txt", "lines": [5500, 5502] }]),
        ),
    ]);
    let view = view_of(&setup, &json);

    let code = step(&view, "big");
    let rows = walk(&code.blocks[0].hunks[0]);
    assert!(code.changed);
    assert_eq!(
        rows,
        vec![
            (DiffLineKind::Added, None, Some(5500), "n5500".to_owned()),
            (DiffLineKind::Added, None, Some(5501), "n5501".to_owned()),
            (DiffLineKind::Added, None, Some(5502), "n5502".to_owned()),
        ]
    );
}

#[test]
fn a_whole_ref_cut_at_2000_rows_is_truncated_with_consistent_counts() {
    let setup = setup();
    setup.commit_file("big.txt", &lines_text(2500));

    let json = steps_story(&[("big", serde_json::json!([{ "path": "big.txt" }]))]);
    let view = view_of(&setup, &json);

    let block = &step(&view, "big").blocks[0];
    let rows: usize = block.hunks.iter().map(|hunk| hunk.lines.len()).sum();
    assert!(block.truncated);
    assert_eq!(rows, 2000);
    assert_eq!(block.hunks[0].new_lines, 2000);
    assert_eq!(block.hunks[0].old_lines, 0);
}

#[test]
fn a_file_deleted_in_the_task_is_a_changed_deleted_block() {
    let setup = setup_with(&[("gone.txt", "one\ntwo\n")]);
    std::fs::remove_file(setup.task.worktree.join("gone.txt")).expect("remove");
    git_in(&setup.task.worktree, &["add", "-A"]);
    git_in(&setup.task.worktree, &["commit", "-q", "-m", "delete"]);

    let json = steps_story(&[("gone", serde_json::json!([{ "path": "gone.txt" }]))]);
    let view = view_of(&setup, &json);

    let code = step(&view, "gone");
    assert_eq!(code.blocks[0].change, Some(FileChange::Deleted));
    assert!(code.changed);
}

fn commit_bytes(setup: &Setup, path: &str, bytes: &[u8]) {
    std::fs::write(setup.task.worktree.join(path), bytes).expect("write");
    git_in(&setup.task.worktree, &["add", "-A"]);
    git_in(&setup.task.worktree, &["commit", "-q", "-m", "binary"]);
}

#[test]
fn a_binary_block_is_changed_and_its_digest_follows_the_binary() {
    let setup = setup();
    commit_bytes(&setup, "logo.bin", &[0, 1, 2, 3]);
    let json = steps_story(&[("bin", serde_json::json!([{ "path": "logo.bin" }]))]);
    let first = view_of(&setup, &json);

    commit_bytes(&setup, "logo.bin", &[0, 9, 8, 7, 6]);
    let second = view_of(&setup, &json);

    assert!(step(&first, "bin").blocks[0].binary);
    assert!(step(&first, "bin").changed);
    assert_ne!(step(&first, "bin").digest, step(&second, "bin").digest);
}

#[test]
fn a_whole_ref_to_an_unchanged_file_is_one_context_hunk_and_unchanged() {
    let setup = setup();
    setup.commit_file("src/a.rs", "one\n");

    let json = steps_story(&[
        ("readme", serde_json::json!([{ "path": "README.md" }])),
        ("code", serde_json::json!([{ "path": "src/a.rs" }])),
    ]);
    let view = view_of(&setup, &json);

    let readme = step(&view, "readme");
    assert!(!readme.changed);
    assert_eq!(readme.blocks[0].hunks.len(), 1);
    assert!(
        readme.blocks[0].hunks[0]
            .lines
            .iter()
            .all(|line| line.kind == DiffLineKind::Context)
    );
}

#[test]
fn a_renamed_path_shows_added_rows_under_the_new_name() {
    let setup = setup_with(&[("old.txt", "one\ntwo\n")]);
    git_in(&setup.task.worktree, &["mv", "old.txt", "new.txt"]);
    git_in(&setup.task.worktree, &["commit", "-q", "-m", "rename"]);

    let json = steps_story(&[
        ("old", serde_json::json!([{ "path": "old.txt" }])),
        ("new", serde_json::json!([{ "path": "new.txt" }])),
    ]);
    let view = view_of(&setup, &json);

    let block = &step(&view, "new").blocks[0];
    assert_eq!(block.change, Some(FileChange::Added));
    assert!(
        block.hunks[0]
            .lines
            .iter()
            .all(|line| line.kind == DiffLineKind::Added)
    );
}

#[test]
fn a_step_whose_code_moves_down_keeps_its_digest() {
    let setup = edited_setup();
    let first = part_view(&setup, 23, 25);

    let moved = format!("{}{}", lines_text(5), edited_text());
    setup.commit_file("src/a.rs", &moved);
    let second = part_view(&setup, 28, 30);

    assert_eq!(step(&first, "part").digest, step(&second, "part").digest);
}

/// A story posted at the first commit of the task: `edit` holds lines 18 to 22 of
/// `src/a.rs` and `tail` its lines 25 to 30. Line 20 is the only change.
fn posted_story() -> (Setup, StoryView) {
    let setup = setup_with(&[("src/a.rs", &base_text())]);
    setup.commit_file("src/a.rs", &base_text().replace("l20\n", "X20\n"));
    let json = steps_story(&[
        (
            "edit",
            serde_json::json!([{ "path": "src/a.rs", "lines": [18, 22] }]),
        ),
        (
            "tail",
            serde_json::json!([{ "path": "src/a.rs", "lines": [25, 30] }]),
        ),
    ]);
    let view = view_of(&setup, &json);

    (setup, view)
}

fn current_view(setup: &Setup) -> StoryView {
    setup
        .projects
        .story_view(setup.task.id)
        .expect("view")
        .expect("story")
}

fn range_of(view: &StoryView, id: &str) -> Option<(u32, u32)> {
    step(view, id).blocks[0].lines
}

fn not_in_story(path: &str, lines: &[(u32, u32)]) -> NotInStory {
    NotInStory {
        path: path.to_owned(),
        lines: lines.to_vec(),
    }
}

#[test]
fn a_story_at_the_head_has_nothing_stale_and_nothing_left_out() {
    let (setup, view) = posted_story();

    assert_eq!(view.head, view.commit);
    assert_eq!(
        view.head,
        git_in(&setup.task.worktree, &["rev-parse", "HEAD"])
    );
    assert!(view.steps.iter().all(|step| !step.stale));
    assert_eq!(view.not_in_story, Vec::new());
}

#[test]
fn an_edit_above_a_step_moves_its_range_and_keeps_its_digest() {
    let (setup, before) = posted_story();
    let text = base_text()
        .replace("l20\n", "X20\n")
        .replace("l2\n", "l2\nnew\n");

    setup.commit_file("src/a.rs", &text);
    let after = current_view(&setup);

    assert_eq!(after.commit, before.commit);
    assert_ne!(after.head, after.commit);
    assert_eq!(range_of(&after, "edit"), Some((19, 23)));
    assert_eq!(range_of(&after, "tail"), Some((26, 31)));
    assert!(after.steps.iter().all(|step| !step.stale));
    assert_eq!(step(&after, "edit").digest, step(&before, "edit").digest);
    assert_eq!(step(&after, "tail").digest, step(&before, "tail").digest);
}

#[test]
fn a_finding_range_moves_with_an_edit_above_it() {
    let setup = setup_with(&[("src/a.rs", &base_text())]);
    setup.commit_file("src/a.rs", &base_text().replace("l20\n", "X20\n"));
    let mut story: serde_json::Value = serde_json::from_str(&steps_story(&[(
        "edit",
        serde_json::json!([{ "path": "src/a.rs", "lines": [18, 22] }]),
    )]))
    .expect("json");
    story["findings"] = serde_json::json!([{
        "id": "odd",
        "title": "Odd",
        "body": "Looks odd.",
        "step": "edit",
        "code": [{ "path": "src/a.rs", "lines": [19, 21] }]
    }]);
    let before = view_of(&setup, &story.to_string());

    setup.commit_file(
        "src/a.rs",
        &base_text()
            .replace("l20\n", "X20\n")
            .replace("l2\n", "l2\nnew\n"),
    );
    let after = current_view(&setup);

    assert_eq!(before.findings[0].code[0].lines, Some([19, 21]));
    assert_eq!(after.findings[0].id, "odd");
    assert_eq!(after.findings[0].code[0].lines, Some([20, 22]));
}

#[test]
fn an_edit_inside_a_range_makes_the_step_stale_with_a_new_digest() {
    let (setup, before) = posted_story();
    let text = base_text()
        .replace("l20\n", "X20\n")
        .replace("l19\n", "Z19\n");

    setup.commit_file("src/a.rs", &text);
    let after = current_view(&setup);

    assert!(step(&after, "edit").stale);
    assert_ne!(step(&after, "edit").digest, step(&before, "edit").digest);
    assert!(!step(&after, "tail").stale);
    assert_eq!(range_of(&after, "edit"), Some((18, 22)));
}

#[test]
fn an_insertion_between_the_ends_of_a_range_makes_the_step_stale() {
    let (setup, before) = posted_story();
    let text = base_text()
        .replace("l20\n", "X20\n")
        .replace("l27\n", "l27\ninserted\n");

    setup.commit_file("src/a.rs", &text);
    let after = current_view(&setup);

    assert!(step(&after, "tail").stale);
    assert_eq!(range_of(&after, "tail"), Some((25, 31)));
    assert_ne!(step(&after, "tail").digest, step(&before, "tail").digest);
    assert!(!step(&after, "edit").stale);
}

#[test]
fn an_insertion_right_after_the_last_line_of_a_range_is_not_stale() {
    let (setup, _) = posted_story();
    let text = base_text()
        .replace("l20\n", "X20\n")
        .replace("l22\n", "l22\ninserted\n");

    setup.commit_file("src/a.rs", &text);
    let after = current_view(&setup);

    assert!(!step(&after, "edit").stale);
    assert_eq!(range_of(&after, "tail"), Some((26, 31)));
}

#[test]
fn a_deleted_file_makes_its_step_stale() {
    let setup = setup_with(&[("src/a.rs", &base_text()), ("src/b.rs", "one\ntwo\n")]);
    setup.commit_file("src/b.rs", "one\nchanged\n");
    let json = steps_story(&[(
        "gone",
        serde_json::json!([{ "path": "src/b.rs", "lines": [1, 2] }]),
    )]);
    view_of(&setup, &json);

    git_in(&setup.task.worktree, &["rm", "-q", "src/b.rs"]);
    git_in(&setup.task.worktree, &["commit", "-q", "-m", "remove"]);
    let after = current_view(&setup);

    assert!(step(&after, "gone").stale);
}

#[test]
fn a_whole_file_ref_to_a_changed_file_is_stale() {
    let setup = setup_with(&[("src/a.rs", &base_text())]);
    setup.commit_file("src/a.rs", &base_text().replace("l20\n", "X20\n"));
    let json = steps_story(&[("all", serde_json::json!([{ "path": "src/a.rs" }]))]);
    let before = view_of(&setup, &json);

    setup.commit_file("src/a.rs", &base_text().replace("l20\n", "Y20\n"));
    let after = current_view(&setup);

    assert!(step(&after, "all").stale);
    assert_ne!(step(&after, "all").digest, step(&before, "all").digest);
}

#[test]
fn a_whole_file_ref_to_an_untouched_file_is_not_stale() {
    let setup = setup_with(&[("src/a.rs", &base_text())]);
    setup.commit_file("src/a.rs", &base_text().replace("l20\n", "X20\n"));
    let json = steps_story(&[("all", serde_json::json!([{ "path": "src/a.rs" }]))]);
    view_of(&setup, &json);

    setup.commit_file("src/other.rs", "x\n");
    let after = current_view(&setup);

    assert!(!step(&after, "all").stale);
}

#[test]
fn added_lines_no_step_covers_are_not_in_the_story() {
    let (setup, _) = posted_story();
    let text = base_text()
        .replace("l20\n", "X20\n")
        .replace("l2\n", "l2\nnew\n");

    setup.commit_file("src/a.rs", &text);

    assert_eq!(
        current_view(&setup).not_in_story,
        [not_in_story("src/a.rs", &[(3, 3)])]
    );
}

#[test]
fn a_deletion_no_step_covers_is_not_in_the_story_at_its_anchor() {
    let (setup, _) = posted_story();
    let text = base_text().replace("l20\n", "X20\n").replace("l10\n", "");

    setup.commit_file("src/a.rs", &text);

    assert_eq!(
        current_view(&setup).not_in_story,
        [not_in_story("src/a.rs", &[(10, 10)])]
    );
}

#[test]
fn a_new_file_is_not_in_the_story() {
    let (setup, _) = posted_story();

    setup.commit_file("src/c.rs", "x\ny\n");

    assert_eq!(
        current_view(&setup).not_in_story,
        [not_in_story("src/c.rs", &[(1, 2)])]
    );
}

#[test]
fn a_deleted_file_no_step_covers_is_not_in_the_story_as_a_whole_file() {
    let setup = setup_with(&[("src/a.rs", &base_text()), ("src/b.rs", "one\n")]);
    setup.commit_file("src/a.rs", &base_text().replace("l20\n", "X20\n"));
    let json = steps_story(&[(
        "edit",
        serde_json::json!([{ "path": "src/a.rs", "lines": [18, 22] }]),
    )]);
    view_of(&setup, &json);

    git_in(&setup.task.worktree, &["rm", "-q", "src/b.rs"]);
    git_in(&setup.task.worktree, &["commit", "-q", "-m", "remove"]);

    assert_eq!(
        current_view(&setup).not_in_story,
        [not_in_story("src/b.rs", &[])]
    );
}

#[test]
fn lines_in_an_other_entry_are_not_in_the_story() {
    let setup = setup_with(&[("src/a.rs", &base_text()), ("Cargo.lock", "a\n")]);
    setup.commit_file("src/a.rs", &base_text().replace("l20\n", "X20\n"));
    setup.commit_file("Cargo.lock", "b\n");
    let mut story: serde_json::Value = serde_json::from_str(&steps_story(&[(
        "edit",
        serde_json::json!([{ "path": "src/a.rs", "lines": [18, 22] }]),
    )]))
    .expect("json");
    story["other"] = serde_json::json!([{ "path": "Cargo.lock", "reason": "Lock file" }]);
    view_of(&setup, &story.to_string());

    setup.commit_file("Cargo.lock", "c\nd\n");

    assert_eq!(current_view(&setup).not_in_story, Vec::new());
}

#[test]
fn replacing_lines_across_the_end_of_a_range_is_stale_and_covers_the_new_lines() {
    let (setup, _) = posted_story();
    let text = base_text()
        .replace("l20\n", "X20\n")
        .replace("l21\nl22\nl23\n", "Y21\nY22\nY23\n");

    setup.commit_file("src/a.rs", &text);
    let after = current_view(&setup);

    assert!(step(&after, "edit").stale);
    assert_eq!(range_of(&after, "edit"), Some((18, 23)));
    assert_eq!(after.not_in_story, Vec::new());
}

#[test]
fn replacing_lines_across_the_start_of_a_range_is_stale_and_covers_the_new_lines() {
    let (setup, _) = posted_story();
    let text = base_text()
        .replace("l20\n", "X20\n")
        .replace("l16\nl17\nl18\n", "Y16\nY17\nY18\n");

    setup.commit_file("src/a.rs", &text);
    let after = current_view(&setup);

    assert!(step(&after, "edit").stale);
    assert_eq!(range_of(&after, "edit"), Some((16, 22)));
    assert_eq!(after.not_in_story, Vec::new());
}

#[test]
fn a_deletion_right_above_a_range_makes_the_step_stale() {
    let (setup, _) = posted_story();
    let text = base_text().replace("l20\n", "X20\n").replace("l17\n", "");

    setup.commit_file("src/a.rs", &text);
    let after = current_view(&setup);

    assert!(step(&after, "edit").stale);
    assert_eq!(after.not_in_story, Vec::new());
}

#[test]
fn a_deletion_at_the_end_of_the_file_right_after_a_range_makes_the_step_stale() {
    let setup = setup_with(&[("src/a.rs", &base_text())]);
    setup.commit_file("src/a.rs", &base_text().replace("l20\n", "X20\n"));
    let json = steps_story(&[
        (
            "edit",
            serde_json::json!([{ "path": "src/a.rs", "lines": [18, 22] }, { "path": "src/a.rs", "lines": [30, 30] }]),
        ),
        (
            "tail",
            serde_json::json!([{ "path": "src/a.rs", "lines": [25, 29] }]),
        ),
    ]);
    view_of(&setup, &json);

    setup.commit_file(
        "src/a.rs",
        &base_text().replace("l20\n", "X20\n").replace("l30\n", ""),
    );
    let after = current_view(&setup);

    assert!(step(&after, "tail").stale);
}

/// A story posted with the step `part` for `src/a.rs` 18 to 22 and an `other` entry for
/// `Cargo.lock`, which the task changed.
fn story_with_other() -> Setup {
    let setup = setup_with(&[("src/a.rs", &base_text()), ("Cargo.lock", "a\n")]);
    setup.commit_file("src/a.rs", &base_text().replace("l20\n", "X20\n"));
    setup.commit_file("Cargo.lock", "b\n");
    let mut story: serde_json::Value = serde_json::from_str(&steps_story(&[(
        "edit",
        serde_json::json!([{ "path": "src/a.rs", "lines": [18, 22] }]),
    )]))
    .expect("json");
    story["other"] = serde_json::json!([{ "path": "Cargo.lock", "reason": "Lock file" }]);
    view_of(&setup, &story.to_string());

    setup
}

#[test]
fn a_story_with_nothing_stale_and_nothing_left_out_is_kept_as_current() {
    let setup = story_with_other();
    setup
        .projects
        .set_story_mark(setup.task.id, "edit", 5, true)
        .expect("mark");
    setup.commit_file("Cargo.lock", "c\nd\n");

    let kept = setup
        .projects
        .keep_story_current(setup.task.id)
        .expect("keep");
    let view = current_view(&setup);

    assert!(kept);
    assert_eq!(view.commit, view.head);
    assert_eq!(
        view.fingerprint,
        setup
            .projects
            .task_diff(setup.task.id, ReviewSource::Merged)
            .expect("diff")
            .fingerprint
    );
    assert_eq!(view.marks.len(), 1);
}

#[test]
fn a_story_with_a_stale_step_is_not_kept() {
    let setup = story_with_other();
    setup.commit_file(
        "src/a.rs",
        &base_text()
            .replace("l20\n", "X20\n")
            .replace("l19\n", "Z19\n"),
    );

    let kept = setup
        .projects
        .keep_story_current(setup.task.id)
        .expect("keep");

    assert!(!kept);
    assert_ne!(current_view(&setup).commit, current_view(&setup).head);
}

#[test]
fn a_story_with_lines_not_in_it_is_not_kept() {
    let setup = story_with_other();
    setup.commit_file("src/c.rs", "x\n");

    let kept = setup
        .projects
        .keep_story_current(setup.task.id)
        .expect("keep");

    assert!(!kept);
}

#[test]
fn a_deletion_right_after_a_range_that_is_not_at_the_end_of_the_file_is_not_stale() {
    let (setup, _) = posted_story();
    let text = base_text().replace("l20\n", "X20\n").replace("l23\n", "");

    setup.commit_file("src/a.rs", &text);

    assert!(!step(&current_view(&setup), "edit").stale);
}
