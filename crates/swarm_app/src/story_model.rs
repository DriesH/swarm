//! Review stories: the data behind the Story mode of Review. Plain data, no gpui entities.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;

use swarm_protocol::story::{Step, Story};
use swarm_protocol::{StoryMark, StoryStepCode, StoryView, TaskId};

/// Where the stories of the tasks stand against the daemon's copy.
#[derive(Clone, Debug, Default)]
pub(crate) struct StorySync {
    /// The tasks whose story was asked for.
    pub(crate) asked: HashSet<TaskId>,
    /// The tasks whose story arrived.
    pub(crate) loaded: HashSet<TaskId>,
    /// The tasks whose story changed while a read was on its way. They read again.
    pub(crate) again: HashSet<TaskId>,
    /// The tasks whose last read failed. They read again when the story changes, a
    /// connection starts or Review opens.
    pub(crate) failed: HashSet<TaskId>,
    /// Checks wanted but not sent yet, the latest per step, in the order they were made.
    queued: HashMap<TaskId, Vec<PendingMark>>,
    /// The check each task has on its way to the daemon. One save runs per task.
    sending: HashMap<TaskId, PendingMark>,
}

/// A check the user made that the daemon may not hold yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingMark {
    pub(crate) step: String,
    pub(crate) digest: u64,
    pub(crate) reviewed: bool,
}

impl PendingMark {
    /// Sets or clears the mark of the step in `marks`.
    pub(crate) fn apply(&self, marks: &mut Vec<StoryMark>) {
        marks.retain(|mark| mark.step != self.step);

        if self.reviewed {
            marks.push(StoryMark {
                step: self.step.clone(),
                digest: self.digest,
            });
        }
    }
}

impl StorySync {
    /// Wants a check sent. It replaces an unsent check of the same step.
    pub(crate) fn queue(&mut self, task: TaskId, mark: PendingMark) {
        let queue = self.queued.entry(task).or_default();

        queue.retain(|queued| queued.step != mark.step);
        queue.push(mark);
    }

    /// The next check to send, unless a save is running. It counts as sending from now on.
    pub(crate) fn begin_save(&mut self, task: TaskId) -> Option<PendingMark> {
        if self.sending.contains_key(&task) {
            return None;
        }

        let queue = self.queued.get_mut(&task)?;
        if queue.is_empty() {
            return None;
        }
        let mark = queue.remove(0);

        self.sending.insert(task, mark.clone());

        Some(mark)
    }

    /// The running save ended. After a failure the unsent checks go too: the daemon's
    /// copy is read again.
    pub(crate) fn end_save(&mut self, task: TaskId, failed: bool) {
        self.sending.remove(&task);

        if failed {
            self.queued.remove(&task);
        }
    }

    /// The checks the daemon may not hold yet, oldest first. A read result gets them on top.
    pub(crate) fn pending(&self, task: TaskId) -> Vec<PendingMark> {
        let sending = self.sending.get(&task).cloned();
        let queued = self.queued.get(&task).into_iter().flatten().cloned();

        sending.into_iter().chain(queued).collect()
    }

    /// A read is on its way.
    pub(crate) fn is_reading(&self, task: TaskId) -> bool {
        self.asked.contains(&task) && !self.loaded.contains(&task)
    }
}

/// A posted story, parsed, with the code of its steps, ready to draw.
#[derive(Clone, Debug)]
pub(crate) struct StoryModel {
    pub(crate) view: Rc<StoryView>,
    pub(crate) story: Story,
    /// Whether each step is reviewed, in step order.
    reviewed: Vec<bool>,
    /// Every step in story order, flattened: flows, then their steps.
    pub(crate) steps: Vec<StepRef>,
    /// The index in `steps` of each flow's first step, and its step count.
    pub(crate) flows: Vec<FlowRange>,
}

/// Where a step sits in the story.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StepRef {
    pub(crate) flow: usize,
    /// The index in its flow.
    pub(crate) step: usize,
    /// The index in `story.lanes`.
    pub(crate) lane: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FlowRange {
    pub(crate) first: usize,
    pub(crate) len: usize,
}

impl StoryModel {
    /// `Err` when the JSON does not parse or does not match `view.steps` (step ids in order).
    pub(crate) fn new(view: Rc<StoryView>, marks: &[StoryMark]) -> Result<Self, String> {
        let story: Story = serde_json::from_str(&view.json)
            .map_err(|error| format!("the story does not parse: {error}"))?;

        let mut steps = Vec::new();
        let mut flows = Vec::new();

        for (flow_index, flow) in story.flows.iter().enumerate() {
            flows.push(FlowRange {
                first: steps.len(),
                len: flow.steps.len(),
            });

            for (step_index, step) in flow.steps.iter().enumerate() {
                let lane = story
                    .lanes
                    .iter()
                    .position(|lane| lane.id == step.lane)
                    .unwrap_or(0);

                steps.push(StepRef {
                    flow: flow_index,
                    step: step_index,
                    lane,
                });
            }
        }

        let matches = steps.len() == view.steps.len()
            && story
                .flows
                .iter()
                .flat_map(|flow| &flow.steps)
                .zip(&view.steps)
                .all(|(step, code)| step.id == code.id);
        if !matches {
            return Err("the story steps do not match the code of the steps".to_owned());
        }

        let mut model = Self {
            view,
            story,
            reviewed: Vec::new(),
            steps,
            flows,
        };
        model.set_marks(marks);

        Ok(model)
    }

    /// Works out which steps are reviewed: a mark counts while the step's code has the
    /// digest it had when the user marked it.
    pub(crate) fn set_marks(&mut self, marks: &[StoryMark]) {
        self.reviewed = self
            .view
            .steps
            .iter()
            .map(|code| {
                marks
                    .iter()
                    .any(|mark| mark.step == code.id && mark.digest == code.digest)
            })
            .collect();
    }

    /// The step at `index` in `steps`.
    pub(crate) fn step(&self, index: usize) -> Option<&Step> {
        let at = self.steps.get(index)?;

        self.story.flows.get(at.flow)?.steps.get(at.step)
    }

    /// The code of the step at `index` in `steps`.
    pub(crate) fn code(&self, index: usize) -> Option<&StoryStepCode> {
        self.view.steps.get(index)
    }

    /// The user marked the step reviewed and its code has not changed since.
    pub(crate) fn is_reviewed(&self, index: usize) -> bool {
        self.reviewed.get(index).copied().unwrap_or(false)
    }

    /// The reviewed steps and all steps.
    pub(crate) fn progress(&self) -> (usize, usize) {
        let reviewed = self.reviewed.iter().filter(|reviewed| **reviewed).count();

        (reviewed, self.steps.len())
    }

    /// The reviewed steps and all steps of one flow.
    pub(crate) fn flow_progress(&self, flow: usize) -> (usize, usize) {
        let Some(range) = self.flows.get(flow) else {
            return (0, 0);
        };
        let reviewed = self
            .reviewed
            .get(range.first..range.first + range.len)
            .map_or(0, |flow| flow.iter().filter(|reviewed| **reviewed).count());

        (reviewed, range.len)
    }

    /// What a screen reader says for the step row. The numbers count within the flow.
    pub(crate) fn step_label(&self, index: usize, open: bool) -> String {
        let (Some(at), Some(data), Some(code)) = (
            self.steps.get(index).copied(),
            self.step(index),
            self.code(index),
        ) else {
            return String::new();
        };
        let lane = self
            .story
            .lanes
            .get(at.lane)
            .map_or("", |lane| lane.label.as_str());
        let changed = if code.changed { "changed" } else { "unchanged" };
        let reviewed = self.reviewed_word(index);
        let length = self.flows.get(at.flow).map_or(0, |range| range.len);

        let mut label = format!(
            "Step {} of {length}, {}, {lane}, {changed}, {reviewed}",
            at.step + 1,
            data.title,
        );
        if open {
            label.push_str(", open");
        }

        label
    }

    fn reviewed_word(&self, index: usize) -> &'static str {
        if self.is_reviewed(index) {
            "reviewed"
        } else {
            "not reviewed"
        }
    }

    /// What a screen reader says for a flow's button: its progress is in the label.
    pub(crate) fn flow_label(&self, flow: usize) -> String {
        let (done, size) = self.flow_progress(flow);
        let title = self
            .story
            .flows
            .get(flow)
            .map_or("", |data| data.title.as_str());

        format!("{title}, {done} of {size} reviewed")
    }

    /// The steps of a flow in the order of the flow map: by lane, then by step. A step's
    /// place in this list is its column in the map's grid.
    pub(crate) fn map_order(&self, flow: usize) -> Vec<usize> {
        let mut order: Vec<usize> = self.flow_steps(flow).collect();

        order.sort_by_key(|index| self.steps.get(*index).map_or(0, |at| at.lane));

        order
    }

    /// What a screen reader says for a dot of the flow map. The number counts in the flow.
    pub(crate) fn dot_label(&self, index: usize) -> String {
        let (Some(at), Some(data)) = (self.steps.get(index), self.step(index)) else {
            return String::new();
        };

        format!(
            "Step {}, {}, {}",
            at.step + 1,
            data.title,
            self.reviewed_word(index),
        )
    }

    /// The tooltip of a dot of the flow map.
    pub(crate) fn dot_tooltip(&self, index: usize) -> String {
        let (Some(at), Some(data)) = (self.steps.get(index), self.step(index)) else {
            return String::new();
        };

        format!(
            "Step {} \u{b7} {} \u{b7} {}",
            at.step + 1,
            data.title,
            self.reviewed_word(index),
        )
    }

    /// Why the story leaves a file out of its steps.
    pub(crate) fn other_reason(&self, path: &str) -> Option<&str> {
        self.story
            .other
            .iter()
            .find(|change| change.path == path)
            .map(|change| change.reason.as_str())
    }

    /// The first other step, in story order, that is reviewed and has a block with the
    /// same path whose lines cover the lines of this block.
    pub(crate) fn reviewed_elsewhere(&self, index: usize, block: usize) -> Option<usize> {
        let wanted = self.code(index)?.blocks.get(block)?;

        (0..self.steps.len())
            .filter(|other| *other != index && self.is_reviewed(*other))
            .find(|other| {
                self.code(*other).is_some_and(|code| {
                    code.blocks.iter().any(|candidate| {
                        candidate.path == wanted.path && covers(candidate.lines, wanted.lines)
                    })
                })
            })
    }

    /// The story is current: its fingerprint equals the Merged diff's.
    pub(crate) fn is_current(&self, merged_fingerprint: Option<u64>) -> bool {
        merged_fingerprint == Some(self.view.fingerprint)
    }

    /// The steps of a flow, as indexes into `steps`.
    pub(crate) fn flow_steps(&self, flow: usize) -> Range<usize> {
        self.flows
            .get(flow)
            .map_or(0..0, |range| range.first..range.first + range.len)
    }

    /// The lane of the step before this one in its flow; `None` for a flow's first step.
    pub(crate) fn previous_lane(&self, index: usize) -> Option<usize> {
        let at = self.steps.get(index)?;

        (at.step > 0).then(|| self.steps[index - 1].lane)
    }

    /// The step is the last of its flow.
    pub(crate) fn is_last(&self, index: usize) -> bool {
        self.steps
            .get(index)
            .and_then(|at| {
                self.flows
                    .get(at.flow)
                    .map(|range| at.step + 1 == range.len)
            })
            .unwrap_or(false)
    }

    /// The first seven characters of the story's commit.
    pub(crate) fn short_commit(&self) -> &str {
        let commit = self.view.commit.as_str();

        commit.get(..7).unwrap_or(commit)
    }

    /// The number of distinct paths over all blocks and `other`.
    pub(crate) fn file_count(&self) -> usize {
        let blocks = self
            .view
            .steps
            .iter()
            .flat_map(|code| &code.blocks)
            .map(|block| block.path.as_str());
        let other = self.story.other.iter().map(|change| change.path.as_str());

        blocks.chain(other).collect::<HashSet<_>>().len()
    }
}

/// A ref without lines covers everything; a range covers a range it contains and never
/// a whole file.
fn covers(have: Option<(u32, u32)>, want: Option<(u32, u32)>) -> bool {
    match (have, want) {
        (None, _) => true,
        (Some(_), None) => false,
        (Some((first, last)), Some((from, to))) => first <= from && to <= last,
    }
}

#[cfg(test)]
mod tests {
    use swarm_protocol::StoryBlock;
    use swarm_protocol::story::{CodeRef, Flow, Lane, OtherChange};

    use super::*;

    fn lane(id: &str, label: &str) -> Lane {
        Lane {
            id: id.to_owned(),
            label: label.to_owned(),
        }
    }

    fn step(id: &str, lane: &str, path: &str, lines: Option<[u32; 2]>) -> Step {
        Step {
            id: id.to_owned(),
            title: format!("Title of {id}"),
            lane: lane.to_owned(),
            depth: 0,
            symbols: Vec::new(),
            what: String::new(),
            code: vec![CodeRef {
                path: path.to_owned(),
                lines,
            }],
            tests: Vec::new(),
        }
    }

    fn code(
        id: &str,
        digest: u64,
        changed: bool,
        path: &str,
        lines: Option<(u32, u32)>,
    ) -> StoryStepCode {
        StoryStepCode {
            id: id.to_owned(),
            digest,
            changed,
            blocks: vec![StoryBlock {
                path: path.to_owned(),
                lines,
                change: None,
                binary: false,
                mode_change: None,
                hunks: Vec::new(),
                truncated: false,
            }],
        }
    }

    /// Two flows over three lanes. `b1` shares code with `a1`; `a2` has a stale mark.
    fn view() -> Rc<StoryView> {
        let story = Story {
            title: "Story".to_owned(),
            overview: String::new(),
            lanes: vec![
                lane("app", "App"),
                lane("daemon", "Daemon"),
                lane("store", "Store"),
            ],
            flows: vec![
                Flow {
                    id: "a".to_owned(),
                    title: "A".to_owned(),
                    summary: String::new(),
                    steps: vec![
                        step("a1", "app", "a.rs", Some([10, 20])),
                        step("a2", "daemon", "b.rs", None),
                        step("a3", "store", "c.rs", Some([1, 5])),
                    ],
                },
                Flow {
                    id: "b".to_owned(),
                    title: "B".to_owned(),
                    summary: String::new(),
                    steps: vec![
                        step("b1", "app", "a.rs", Some([12, 15])),
                        step("b2", "gone", "b.rs", Some([5, 8])),
                    ],
                },
            ],
            other: vec![
                OtherChange {
                    path: "Cargo.lock".to_owned(),
                    reason: "Lock file".to_owned(),
                },
                OtherChange {
                    path: "a.rs".to_owned(),
                    reason: "Also here".to_owned(),
                },
            ],
            findings: Vec::new(),
        };

        Rc::new(StoryView {
            task: TaskId(1),
            commit: "abc".to_owned(),
            fingerprint: 0x22,
            json: serde_json::to_string(&story).expect("the story serializes"),
            posted_at: 0,
            steps: vec![
                code("a1", 1, true, "a.rs", Some((10, 20))),
                code("a2", 2, true, "b.rs", None),
                code("a3", 3, false, "c.rs", Some((1, 5))),
                code("b1", 4, true, "a.rs", Some((12, 15))),
                code("b2", 5, true, "b.rs", Some((5, 8))),
            ],
            marks: Vec::new(),
        })
    }

    fn model() -> StoryModel {
        let view = view();
        let marks = marks();

        StoryModel::new(view, &marks).expect("the story matches")
    }

    fn marks() -> Vec<StoryMark> {
        vec![
            StoryMark {
                step: "a1".to_owned(),
                digest: 1,
            },
            StoryMark {
                step: "a2".to_owned(),
                digest: 99,
            },
        ]
    }

    fn pending(step: &str, reviewed: bool) -> PendingMark {
        PendingMark {
            step: step.to_owned(),
            digest: 1,
            reviewed,
        }
    }

    #[test]
    fn new_flattens_the_steps_and_flows() {
        let model = model();

        assert_eq!(model.steps.len(), 5);
        assert_eq!(
            model.flows,
            vec![
                FlowRange { first: 0, len: 3 },
                FlowRange { first: 3, len: 2 }
            ]
        );
        assert_eq!(
            model.steps[3],
            StepRef {
                flow: 1,
                step: 0,
                lane: 0
            }
        );
    }

    #[test]
    fn flow_steps_are_the_indexes_of_one_flow() {
        let model = model();

        assert_eq!(model.flow_steps(1), 3..5);
        assert_eq!(model.flow_steps(7), 0..0);
    }

    #[test]
    fn the_previous_lane_is_the_step_before_in_the_same_flow() {
        let model = model();

        assert_eq!(model.previous_lane(0), None);
        assert_eq!(model.previous_lane(1), Some(0));
        assert_eq!(model.previous_lane(3), None);
    }

    #[test]
    fn the_last_step_of_each_flow_is_last() {
        let model = model();
        let last: Vec<bool> = (0..5).map(|index| model.is_last(index)).collect();

        assert_eq!(last, [false, false, true, false, true]);
    }

    #[test]
    fn a_short_commit_keeps_at_most_seven_characters() {
        let mut view = (*view()).clone();
        let short = StoryModel::new(Rc::new(view.clone()), &[]).expect("the story matches");
        view.commit = "0123456789abcdef".to_owned();
        let long = StoryModel::new(Rc::new(view), &[]).expect("the story matches");

        assert_eq!(short.short_commit(), "abc");
        assert_eq!(long.short_commit(), "0123456");
    }

    #[test]
    fn new_maps_an_unknown_lane_to_the_first() {
        assert_eq!(model().steps[4].lane, 0);
    }

    #[test]
    fn new_fails_on_bad_json() {
        let mut bad = (*view()).clone();
        bad.json = "{".to_owned();

        assert!(StoryModel::new(Rc::new(bad), &[]).is_err());
    }

    #[test]
    fn new_fails_when_the_steps_do_not_match() {
        let mut bad = (*view()).clone();
        bad.steps.swap(0, 1);

        assert!(StoryModel::new(Rc::new(bad), &[]).is_err());
    }

    #[test]
    fn step_and_code_follow_story_order() {
        let model = model();

        assert_eq!(model.step(3).map(|step| step.id.as_str()), Some("b1"));
        assert_eq!(model.code(3).map(|code| code.id.as_str()), Some("b1"));
    }

    #[test]
    fn step_and_code_are_none_past_the_end() {
        let model = model();

        assert!(model.step(5).is_none());
        assert!(model.code(5).is_none());
        assert!(!model.is_reviewed(5));
        assert_eq!(model.step_label(5, false), "");
    }

    #[test]
    fn a_mark_with_a_stale_digest_does_not_count() {
        let model = model();

        assert!(model.is_reviewed(0));
        assert!(!model.is_reviewed(1));
    }

    #[test]
    fn progress_counts_reviewed_steps_of_all() {
        assert_eq!(model().progress(), (1, 5));
    }

    #[test]
    fn flow_progress_counts_within_the_flow() {
        let model = model();

        assert_eq!(model.flow_progress(0), (1, 3));
        assert_eq!(model.flow_progress(1), (0, 2));
        assert_eq!(model.flow_progress(2), (0, 0));
    }

    #[test]
    fn step_label_numbers_within_the_flow() {
        assert_eq!(
            model().step_label(4, false),
            "Step 2 of 2, Title of b2, App, changed, not reviewed"
        );
    }

    #[test]
    fn step_label_says_unchanged_reviewed_and_open() {
        let model = model();

        assert_eq!(
            model.step_label(0, true),
            "Step 1 of 3, Title of a1, App, changed, reviewed, open"
        );
        assert_eq!(
            model.step_label(2, false),
            "Step 3 of 3, Title of a3, Store, unchanged, not reviewed"
        );
    }

    #[test]
    fn a_flow_label_says_its_progress() {
        assert_eq!(model().flow_label(0), "A, 1 of 3 reviewed");
    }

    #[test]
    fn the_map_order_sorts_a_flows_steps_by_lane_then_step() {
        let mut view = (*view()).clone();
        let mut story: Story = serde_json::from_str(&view.json).expect("the story parses");
        story.flows[0].steps[0].lane = "store".to_owned();
        story.flows[0].steps[2].lane = "app".to_owned();
        view.json = serde_json::to_string(&story).expect("the story serializes");
        let model = StoryModel::new(Rc::new(view), &[]).expect("the story matches");

        assert_eq!(model.map_order(0), [2, 1, 0]);
        assert_eq!(model.map_order(1), [3, 4]);
    }

    #[test]
    fn a_dot_label_numbers_within_the_flow_and_says_the_check() {
        let model = model();

        assert_eq!(model.dot_label(0), "Step 1, Title of a1, reviewed");
        assert_eq!(model.dot_label(4), "Step 2, Title of b2, not reviewed");
    }

    #[test]
    fn a_dot_tooltip_separates_with_dots() {
        assert_eq!(
            model().dot_tooltip(3),
            "Step 1 \u{b7} Title of b1 \u{b7} not reviewed"
        );
    }

    #[test]
    fn other_reason_finds_the_reason_of_a_path() {
        let model = model();

        assert_eq!(model.other_reason("Cargo.lock"), Some("Lock file"));
        assert_eq!(model.other_reason("nope.rs"), None);
    }

    #[test]
    fn reviewed_elsewhere_finds_a_reviewed_step_that_covers_the_range() {
        assert_eq!(model().reviewed_elsewhere(3, 0), Some(0));
    }

    #[test]
    fn reviewed_elsewhere_ignores_the_step_itself() {
        assert_eq!(model().reviewed_elsewhere(0, 0), None);
    }

    #[test]
    fn reviewed_elsewhere_ignores_a_stale_mark() {
        assert_eq!(model().reviewed_elsewhere(4, 0), None);
    }

    #[test]
    fn reviewed_elsewhere_is_none_for_a_missing_block() {
        assert_eq!(model().reviewed_elsewhere(3, 7), None);
    }

    #[test]
    fn a_range_never_covers_a_whole_file() {
        assert!(!covers(Some((1, 100)), None));
        assert!(covers(None, None));
        assert!(covers(None, Some((3, 4))));
        assert!(covers(Some((1, 10)), Some((2, 10))));
        assert!(!covers(Some((5, 10)), Some((2, 6))));
    }

    #[test]
    fn is_current_compares_the_fingerprint() {
        let model = model();

        assert!(model.is_current(Some(0x22)));
        assert!(!model.is_current(Some(0x23)));
        assert!(!model.is_current(None));
    }

    #[test]
    fn file_count_counts_distinct_paths() {
        assert_eq!(model().file_count(), 4);
    }

    #[test]
    fn set_marks_works_out_the_reviewed_steps_again() {
        let mut model = model();

        model.set_marks(&[StoryMark {
            step: "b1".to_owned(),
            digest: 4,
        }]);

        assert_eq!(model.progress(), (1, 5));
        assert!(model.is_reviewed(3));
        assert!(!model.is_reviewed(0));
    }

    #[test]
    fn applying_a_pending_mark_sets_and_clears_a_mark() {
        let mut marks = marks();

        pending("a3", true).apply(&mut marks);
        let set = marks.len();
        pending("a1", false).apply(&mut marks);

        assert_eq!(set, 3);
        assert!(marks.iter().all(|mark| mark.step != "a1"));
    }

    #[test]
    fn a_queued_check_replaces_an_unsent_one_of_the_same_step() {
        let mut sync = StorySync::default();
        let task = TaskId(1);

        sync.queue(task, pending("a1", true));
        sync.queue(task, pending("a2", true));
        sync.queue(task, pending("a1", false));

        assert_eq!(
            sync.pending(task),
            [pending("a2", true), pending("a1", false)]
        );
    }

    #[test]
    fn one_save_runs_per_task_and_the_next_goes_when_it_ends() {
        let mut sync = StorySync::default();
        let task = TaskId(1);
        sync.queue(task, pending("a1", true));
        sync.queue(task, pending("a2", true));

        let first = sync.begin_save(task);
        let blocked = sync.begin_save(task);
        sync.end_save(task, false);
        let second = sync.begin_save(task);

        assert_eq!(first, Some(pending("a1", true)));
        assert_eq!(blocked, None);
        assert_eq!(second, Some(pending("a2", true)));
    }

    #[test]
    fn a_running_save_still_counts_as_pending_for_a_read() {
        let mut sync = StorySync::default();
        let task = TaskId(1);
        sync.queue(task, pending("a1", true));
        sync.begin_save(task);
        sync.queue(task, pending("a2", true));

        assert_eq!(
            sync.pending(task),
            [pending("a1", true), pending("a2", true)]
        );
    }

    #[test]
    fn a_failed_save_drops_the_unsent_checks() {
        let mut sync = StorySync::default();
        let task = TaskId(1);
        sync.queue(task, pending("a1", true));
        sync.begin_save(task);
        sync.queue(task, pending("a2", true));

        sync.end_save(task, true);

        assert!(sync.pending(task).is_empty());
    }

    #[test]
    fn a_read_is_on_its_way_between_asking_and_loading() {
        let mut sync = StorySync::default();
        let task = TaskId(1);

        sync.asked.insert(task);
        let reading = sync.is_reading(task);
        sync.loaded.insert(task);

        assert!(reading);
        assert!(!sync.is_reading(task));
    }
}
