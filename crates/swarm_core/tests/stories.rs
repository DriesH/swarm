//! Review stories: the check against the Merged diff of a task, and what is kept.

#![expect(clippy::expect_used, reason = "test helpers panic on failure")]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use swarm_core::store::Store;
use swarm_core::{Projects, StoryPosted};
use swarm_protocol::{AgentId, CreateTask, ReviewSource, TaskBranch, TaskInfo};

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
    let repo = Repo::new();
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
