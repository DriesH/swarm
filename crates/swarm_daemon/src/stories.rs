//! The review story: holds "ready for review" until the story writer has posted a story
//! for the task's changes, or the orchestrator did not start one.

use std::sync::{Arc, Weak};

use swarm_core::store::NewMessage;
use swarm_protocol::{MessageKind, ReviewSource};

use crate::Services;
use crate::agents::ReviewReady;

const ASK: &str = "Every worker is done. Start the story writer with `swarm story start`. It writes the review story and reports when it is posted. Do not write the story yourself.";

/// Makes every task that is ready for review ask for a story first, when it needs one.
pub(crate) fn watch(services: &Arc<Services>) {
    let weak: Weak<Services> = Arc::downgrade(services);

    services.agents.on_ready(Arc::new(move |ready| {
        if let Some(services) = weak.upgrade() {
            decide(&services, &ready);
        }
    }));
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

    if !agents.write_stories() {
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
            agents.announce_ready(ready);

            return;
        }
    };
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

    if !agents.hold_review(ready, fingerprint) {
        return;
    }

    let posted = services.messages.post(&NewMessage {
        project: ready.orchestrator.project,
        task: Some(task),
        from: None,
        to: ready.orchestrator.id,
        kind: MessageKind::Story,
        text: ASK,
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
    use super::*;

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
