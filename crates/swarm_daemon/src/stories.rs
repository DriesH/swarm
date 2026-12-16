//! The review story: holds "ready for review" until the story writer has posted a story
//! for the task's changes, or the orchestrator did not start one.

use std::sync::{Arc, Weak};

use anyhow::{Result, bail};
use swarm_core::store::NewMessage;
use swarm_protocol::story::{not_in_story_line, out_of_date_line};
use swarm_protocol::{AgentRole, Event, MessageKind, ReviewSource, StoryView, TaskId};

use crate::Services;
use crate::agents::{ReviewReady, Swarm, lock};

const ASK: &str = "The work is done. Start the story writer with `swarm story start`. It writes the review story and reports when it is posted. Do not write the story yourself.";

/// The most bytes of a refresh message.
const MESSAGE_BYTES: usize = 4 << 10;

const REFRESH: &str = "The review story is out of date. Start the story writer with `swarm story start`. It refreshes the story and reports when it is posted. Do not write the story yourself.";

/// Makes every task that is ready for review ask for a story first, when it needs one.
pub(crate) fn watch(services: &Arc<Services>) {
    let weak: Weak<Services> = Arc::downgrade(services);

    services.agents.on_ready(Arc::new(move |ready| {
        if let Some(services) = weak.upgrade() {
            decide(&services, &ready);
        }
    }));
}

/// The ids of the steps that are out of date.
pub(crate) fn stale_steps(view: &StoryView) -> Vec<String> {
    view.steps
        .iter()
        .filter(|step| step.stale)
        .map(|step| step.id.clone())
        .collect()
}

/// The message that asks for a story: a refresh when the task has one already.
fn ask_text(story: Option<&StoryView>) -> String {
    let Some(view) = story else {
        return ASK.to_owned();
    };

    let head = format!("{REFRESH}\n");
    // Room for the two line breaks that join the lists.
    let room = MESSAGE_BYTES - head.len() - 2;
    let stale = stale_steps(view);

    let out_of_date = out_of_date_line(&stale, Some(room / 2));
    let not_in_story = not_in_story_line(
        &view.not_in_story,
        Some(room.saturating_sub(out_of_date.len())),
    );

    format!("{head}{out_of_date}\n{not_in_story}")
}

/// The name of a story writer of the task that works, if one does.
pub(crate) fn busy_writer(services: &Services, task: TaskId) -> Result<Option<String>> {
    let agents = lock(&services.store).list_agents(task)?;

    Ok(agents
        .into_iter()
        .find(|agent| agent.role == AgentRole::Worker && agent.story_writer && agent.is_busy())
        .map(|agent| agent.name))
}

/// Asks the orchestrator to refresh the story of the task now. The next "ready for
/// review" does not ask again.
pub(crate) fn refresh(services: &Services, task: TaskId) -> Result<()> {
    if !services.agents.write_stories() {
        bail!("review stories are off (Settings › General)");
    }

    let Some(view) = services.projects.story_view(task)? else {
        bail!("the task has no review story");
    };
    let fingerprint = services
        .projects
        .task_diff(task, ReviewSource::Merged)?
        .fingerprint;
    if view.fingerprint == fingerprint {
        bail!("the review story is current");
    }
    if let Some(name) = busy_writer(services, task)? {
        bail!("the story writer {name} is still working");
    }
    if services.projects.keep_story_current(task)? {
        services.clients.broadcast(&Event::StoryChanged { task });

        return Ok(());
    }

    let orchestrator = lock(&services.store)
        .list_agents(task)?
        .into_iter()
        .find(|agent| agent.role == AgentRole::Orchestrator);
    let Some(orchestrator) = orchestrator else {
        bail!("the task has no orchestrator");
    };

    services.agents.resume_for_message(orchestrator.id)?;
    if !services.agents.mark_story_asked(task, fingerprint) {
        bail!("the story was asked for already");
    }

    let posted = services.messages.post(&NewMessage {
        project: orchestrator.project,
        task: Some(task),
        from: None,
        to: orchestrator.id,
        kind: MessageKind::Story,
        text: &ask_text(Some(&view)),
        delivered: false,
    });
    if let Err(error) = posted {
        services.agents.forget_story_ask(task, fingerprint);

        return Err(error);
    }
    services.agents.deliver_unread(orchestrator.id);

    Ok(())
}

/// What to do when a task is ready for review.
#[derive(Debug, PartialEq, Eq)]
enum Decision {
    Announce,
    AskForStory,
}

/// A story is asked for only when stories are on, the task changed files, and neither a
/// story nor an ask exists for the current fingerprint.
fn decision(
    write_stories: bool,
    changed: bool,
    fingerprint: u64,
    story: Option<u64>,
    asked: Option<u64>,
) -> Decision {
    if !write_stories || !changed || story == Some(fingerprint) || asked == Some(fingerprint) {
        return Decision::Announce;
    }

    Decision::AskForStory
}

/// Sends the notice now, or asks the orchestrator for a story and holds the notice.
fn decide(services: &Services, ready: &ReviewReady) {
    let agents = &services.agents;
    let task = ready.task;

    let write_stories = agents.write_stories();
    let workerless = ready.swarm == Swarm::Workerless;
    if !write_stories && !workerless {
        agents.announce_ready(ready);

        return;
    }

    let diff = match services.projects.task_diff(task, ReviewSource::Merged) {
        Ok(diff) => diff,
        Err(error) => {
            log::warn!(
                "cannot read the changes of task {} for a story: {error}",
                task.0
            );
            if !workerless {
                agents.announce_ready(ready);
            }

            return;
        }
    };
    if workerless {
        let new_head = agents.notified_head(task).as_deref() != Some(diff.head.as_str());
        if diff.stat.files == 0 || !new_head {
            return;
        }
    }

    let ready = &ReviewReady {
        head: workerless.then(|| diff.head.clone()),
        ..ready.clone()
    };
    if !write_stories {
        agents.announce_ready(ready);

        return;
    }

    let story = match services.projects.story(task) {
        Ok(story) => story.map(|story| story.fingerprint),
        Err(error) => {
            log::warn!("cannot read the story of task {}: {error}", task.0);
            agents.announce_ready(ready);

            return;
        }
    };

    let fingerprint = diff.fingerprint;
    let choice = decision(
        true,
        diff.stat.files != 0,
        fingerprint,
        story,
        agents.story_asked(task),
    );
    if choice == Decision::Announce {
        agents.announce_ready(ready);

        return;
    }

    if story.is_some() {
        match services.projects.keep_story_current(task) {
            Ok(true) => {
                services.clients.broadcast(&Event::StoryChanged { task });
                agents.announce_ready(ready);

                return;
            }
            Ok(false) => {}
            Err(error) => log::warn!("cannot keep the story of task {}: {error}", task.0),
        }
    }

    let view = match story {
        Some(_) => match services.projects.story_view(task) {
            Ok(view) => view,
            Err(error) => {
                log::warn!("cannot read the story of task {}: {error}", task.0);
                agents.announce_ready(ready);

                return;
            }
        },
        None => None,
    };
    let text = ask_text(view.as_ref());

    if !agents.hold_review(ready, fingerprint) {
        return;
    }

    let posted = services.messages.post(&NewMessage {
        project: ready.orchestrator.project,
        task: Some(task),
        from: None,
        to: ready.orchestrator.id,
        kind: MessageKind::Story,
        text: &text,
        delivered: false,
    });
    match posted {
        Ok(_) => agents.deliver_unread(ready.orchestrator.id),
        Err(error) => {
            log::error!("cannot ask for the story of task {}: {error}", task.0);
            agents.release_hold(ready, fingerprint);
            agents.send_ready_notice(ready);
        }
    }
}

#[cfg(test)]
mod tests {
    use swarm_protocol::{NotInStory, StoryStepCode};

    use super::*;

    fn view(stale: &[&str], not_in_story: Vec<NotInStory>) -> StoryView {
        StoryView {
            task: TaskId(1),
            commit: "a".to_owned(),
            head: "b".to_owned(),
            fingerprint: 1,
            json: String::new(),
            posted_at: 0,
            steps: ["fresh"]
                .iter()
                .chain(stale)
                .map(|id| StoryStepCode {
                    id: (*id).to_owned(),
                    digest: 0,
                    changed: true,
                    stale: *id != "fresh",
                    blocks: Vec::new(),
                })
                .collect(),
            not_in_story,
            findings: Vec::new(),
            marks: Vec::new(),
            dismissed: Vec::new(),
        }
    }

    #[test]
    fn no_story_asks_for_one() {
        assert_eq!(ask_text(None), ASK);
    }

    #[test]
    fn a_story_that_is_out_of_date_asks_for_a_refresh_with_both_lists() {
        let files = vec![
            NotInStory {
                path: "src/a.rs".to_owned(),
                lines: vec![(3, 5)],
            },
            NotInStory {
                path: "b.rs".to_owned(),
                lines: Vec::new(),
            },
        ];

        let text = ask_text(Some(&view(&["one", "two"], files)));

        assert_eq!(
            text,
            format!("{REFRESH}\nOut of date: one, two\nNot in story: \"src/a.rs\":3-5, \"b.rs\"")
        );
    }

    #[test]
    fn a_refresh_with_nothing_listed_says_none() {
        let text = ask_text(Some(&view(&[], Vec::new())));

        assert!(
            text.ends_with("Out of date: none\nNot in story: none"),
            "{text}"
        );
    }

    #[test]
    fn a_long_refresh_is_cut_under_4_kib() {
        let ids: Vec<String> = (0..2_000).map(|number| format!("step-{number}")).collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let files = (0..2_000)
            .map(|number| NotInStory {
                path: format!("src/file_{number}.rs"),
                lines: vec![(1, 2)],
            })
            .collect();

        let text = ask_text(Some(&view(&ids, files)));

        assert!(text.len() < MESSAGE_BYTES, "{}", text.len());
        assert_eq!(text.matches(", …").count(), 2);
    }

    #[test]
    fn stories_off_announces() {
        assert_eq!(decision(false, true, 1, None, None), Decision::Announce);
    }

    #[test]
    fn no_changed_files_announces() {
        assert_eq!(decision(true, false, 1, None, None), Decision::Announce);
    }

    #[test]
    fn a_story_for_the_fingerprint_announces() {
        assert_eq!(decision(true, true, 1, Some(1), None), Decision::Announce);
    }

    #[test]
    fn an_ask_for_the_fingerprint_announces() {
        assert_eq!(decision(true, true, 1, None, Some(1)), Decision::Announce);
    }

    #[test]
    fn no_story_and_no_ask_asks_for_a_story() {
        assert_eq!(decision(true, true, 1, None, None), Decision::AskForStory);
    }

    #[test]
    fn a_new_commit_asks_again_after_a_story() {
        assert_eq!(
            decision(true, true, 2, Some(1), Some(1)),
            Decision::AskForStory
        );
    }
}
