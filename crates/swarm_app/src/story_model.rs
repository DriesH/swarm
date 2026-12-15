//! Review stories: the data behind the Story mode of Review. Plain data, no gpui entities.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;

use swarm_protocol::story::{CodeRef, Finding, Step, Story};
use swarm_protocol::{NotInStory, ReviewComment, StoryMark, StoryStepCode, StoryView, TaskId};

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
    /// Changes wanted but not sent yet, the latest per step or finding, in the order they
    /// were made.
    queued: HashMap<TaskId, Vec<PendingSave>>,
    /// The change each task has on its way to the daemon. One save runs per task.
    sending: HashMap<TaskId, PendingSave>,
}

/// Where the refresh of a story that is out of date stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refresh {
    /// Agents work. Their next "ready for review" refreshes the story.
    Queued,
    /// All agents are done: the user can start the refresh.
    Ready,
    /// The story writer works.
    Running,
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

/// A finding the user marked as not an issue, or took back, that the daemon may not hold yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingDismissal {
    pub(crate) finding: String,
    pub(crate) dismissed: bool,
}

impl PendingDismissal {
    /// Sets or clears the finding in the `dismissed` list.
    pub(crate) fn apply(&self, dismissed: &mut Vec<String>) {
        dismissed.retain(|id| *id != self.finding);

        if self.dismissed {
            dismissed.push(self.finding.clone());
        }
    }
}

/// A change of the user that the daemon may not hold yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PendingSave {
    Mark(PendingMark),
    Dismissal(PendingDismissal),
}

impl PendingSave {
    /// Both change the same step's check, or the same finding's mark.
    fn same_target(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Mark(a), Self::Mark(b)) => a.step == b.step,
            (Self::Dismissal(a), Self::Dismissal(b)) => a.finding == b.finding,
            _ => false,
        }
    }

    /// Puts the change on top of what the daemon sent.
    pub(crate) fn apply(&self, marks: &mut Vec<StoryMark>, dismissed: &mut Vec<String>) {
        match self {
            Self::Mark(mark) => mark.apply(marks),
            Self::Dismissal(dismissal) => dismissal.apply(dismissed),
        }
    }
}

impl From<PendingMark> for PendingSave {
    fn from(mark: PendingMark) -> Self {
        Self::Mark(mark)
    }
}

impl From<PendingDismissal> for PendingSave {
    fn from(dismissal: PendingDismissal) -> Self {
        Self::Dismissal(dismissal)
    }
}

impl StorySync {
    /// Wants a change sent. It replaces an unsent change of the same step or finding.
    pub(crate) fn queue(&mut self, task: TaskId, save: impl Into<PendingSave>) {
        let save = save.into();
        let queue = self.queued.entry(task).or_default();

        queue.retain(|queued| !queued.same_target(&save));
        queue.push(save);
    }

    /// The next change to send, unless a save is running. It counts as sending from now on.
    pub(crate) fn begin_save(&mut self, task: TaskId) -> Option<PendingSave> {
        if self.sending.contains_key(&task) {
            return None;
        }

        let queue = self.queued.get_mut(&task)?;
        if queue.is_empty() {
            return None;
        }
        let save = queue.remove(0);

        self.sending.insert(task, save.clone());

        Some(save)
    }

    /// The running save ended. After a failure the unsent changes go too: the daemon's
    /// copy is read again.
    pub(crate) fn end_save(&mut self, task: TaskId, failed: bool) {
        self.sending.remove(&task);

        if failed {
            self.queued.remove(&task);
        }
    }

    /// The changes the daemon may not hold yet, oldest first. A read result gets them on top.
    pub(crate) fn pending(&self, task: TaskId) -> Vec<PendingSave> {
        let sending = self.sending.get(&task).cloned();
        let queued = self.queued.get(&task).into_iter().flatten().cloned();

        sending.into_iter().chain(queued).collect()
    }

    /// A read is on its way.
    pub(crate) fn is_reading(&self, task: TaskId) -> bool {
        self.asked.contains(&task) && !self.loaded.contains(&task)
    }

    /// The daemon's story may differ from the one read. `true` when a new read can start
    /// now; a read on its way reads once more when it ends. A story never read stays so.
    pub(crate) fn changed(&mut self, task: TaskId) -> bool {
        if self.is_reading(task) {
            self.again.insert(task);

            return false;
        }

        self.loaded.contains(&task)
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
    /// The findings of each step, in step order: indexes into `story.findings`.
    step_findings: Vec<Vec<usize>>,
    /// The findings that name no step.
    story_findings: Vec<usize>,
    /// The new-side line ranges of the findings on each block of each step.
    finding_lines: Vec<Vec<Vec<(u32, u32)>>>,
    /// The code refs of each finding at the Merged head, parallel to `story.findings`.
    finding_codes: Vec<Vec<CodeRef>>,
    decisions: Decisions,
}

/// Where a finding stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FindingState {
    ToDecide,
    Raised,
    Dismissed,
}

/// What the user decided about the findings: the ones marked as not an issue, and the
/// ones a comment raised.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Decisions {
    dismissed: HashSet<String>,
    raised: HashSet<String>,
}

impl Decisions {
    pub(crate) fn new(dismissed: &[String], comments: &[ReviewComment]) -> Self {
        let raised = comments
            .iter()
            .filter_map(|comment| comment.anchor.step()?.finding.clone())
            .collect();

        Self {
            dismissed: dismissed.iter().cloned().collect(),
            raised,
        }
    }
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

        let mut step_findings = vec![Vec::new(); steps.len()];
        let mut story_findings = Vec::new();

        for (index, finding) in story.findings.iter().enumerate() {
            match &finding.step {
                None => story_findings.push(index),
                Some(id) => {
                    if let Some(step) = view.steps.iter().position(|code| code.id == *id) {
                        step_findings[step].push(index);
                    }
                }
            }
        }

        let mut model = Self {
            view,
            story,
            reviewed: Vec::new(),
            steps,
            flows,
            step_findings,
            story_findings,
            finding_lines: Vec::new(),
            finding_codes: Vec::new(),
            decisions: Decisions::default(),
        };
        model.finding_codes = model.mapped_finding_codes();
        model.set_marks(marks);
        model.finding_lines = (0..model.steps.len())
            .map(|step| {
                let blocks = model.code(step).map_or(0, |code| code.blocks.len());

                (0..blocks)
                    .map(|block| model.lines_of_findings(step, block))
                    .collect()
            })
            .collect();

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
        if let Some(findings) = self.finding_count(index) {
            label.push_str(", ");
            label.push_str(&findings);
        }
        if open {
            label.push_str(", open");
        }
        if code.stale {
            label.push_str(", out of date");
        }

        label
    }

    /// "1 finding" or "3 findings" for a step; `None` without findings.
    pub(crate) fn finding_count(&self, step: usize) -> Option<String> {
        match self.findings_of(step).len() {
            0 => None,
            1 => Some("1 finding".to_owned()),
            many => Some(format!("{many} findings")),
        }
    }

    /// The findings of a step: indexes into `story.findings`.
    pub(crate) fn findings_of(&self, step: usize) -> &[usize] {
        self.step_findings.get(step).map_or(&[], Vec::as_slice)
    }

    /// The findings that name no step.
    pub(crate) fn story_findings(&self) -> &[usize] {
        &self.story_findings
    }

    pub(crate) fn finding(&self, index: usize) -> Option<&Finding> {
        self.story.findings.get(index)
    }

    pub(crate) fn decisions(&self) -> &Decisions {
        &self.decisions
    }

    pub(crate) fn set_decisions(&mut self, decisions: Decisions) {
        self.decisions = decisions;
    }

    /// Raised wins over not an issue.
    pub(crate) fn finding_state(&self, index: usize) -> FindingState {
        let Some(finding) = self.finding(index) else {
            return FindingState::ToDecide;
        };

        if self.decisions.raised.contains(&finding.id) {
            FindingState::Raised
        } else if self.decisions.dismissed.contains(&finding.id) {
            FindingState::Dismissed
        } else {
            FindingState::ToDecide
        }
    }

    /// Every finding in story order: those of the steps in step order, then the story's.
    fn finding_order(&self) -> impl Iterator<Item = usize> + '_ {
        self.step_findings
            .iter()
            .flatten()
            .chain(self.story_findings())
            .copied()
    }

    /// The findings that are neither raised nor dismissed, in story order.
    pub(crate) fn to_decide(&self) -> Vec<usize> {
        self.finding_order()
            .filter(|index| self.finding_state(*index) == FindingState::ToDecide)
            .collect()
    }

    /// The first finding to decide after `after`, wrapping round. `None` for `after`
    /// starts at the first finding.
    pub(crate) fn next_to_decide(&self, after: Option<usize>) -> Option<usize> {
        let order: Vec<usize> = self.finding_order().collect();
        let start = after
            .and_then(|finding| order.iter().position(|index| *index == finding))
            .map_or(0, |at| at + 1);

        order[start..]
            .iter()
            .chain(&order[..start])
            .copied()
            .find(|index| self.finding_state(*index) == FindingState::ToDecide)
    }

    /// The last finding, in story order, on a step up to and including `step`.
    pub(crate) fn last_finding_through(&self, step: usize) -> Option<usize> {
        self.step_findings
            .iter()
            .take(step.saturating_add(1))
            .flatten()
            .next_back()
            .copied()
    }

    /// The step a finding names, as an index into `steps`.
    pub(crate) fn finding_step(&self, index: usize) -> Option<usize> {
        self.step_findings
            .iter()
            .position(|findings| findings.contains(&index))
    }

    /// Where a finding is: "Step 2 · The flow", or "Story".
    pub(crate) fn finding_place(&self, index: usize) -> String {
        let Some(step) = self.finding_step(index) else {
            return "Story".to_owned();
        };
        let Some(at) = self.steps.get(step) else {
            return "Story".to_owned();
        };
        let flow = self
            .story
            .flows
            .get(at.flow)
            .map_or("", |flow| flow.title.as_str());

        format!("Step {} \u{b7} {flow}", at.step + 1)
    }

    /// What a screen reader says for a finding's card.
    pub(crate) fn finding_label(&self, index: usize) -> String {
        let state = match self.finding_state(index) {
            FindingState::ToDecide => "to decide",
            FindingState::Raised => "raised",
            FindingState::Dismissed => "not an issue",
        };

        format!("Finding, {state}")
    }

    /// What a screen reader says for a row of the To decide list. `place` counts from 0.
    pub(crate) fn decide_label(&self, place: usize, total: usize, index: usize) -> String {
        let title = self
            .finding(index)
            .map_or("", |finding| finding.title.as_str());

        format!(
            "Finding {} of {total}, {title}, {}, to decide",
            place + 1,
            self.finding_place(index),
        )
    }

    /// The code refs of a finding at the Merged head. A finding the daemon sent no refs
    /// for keeps the refs it was posted with.
    pub(crate) fn finding_code(&self, index: usize) -> &[CodeRef] {
        self.finding_codes.get(index).map_or(&[], Vec::as_slice)
    }

    fn mapped_finding_codes(&self) -> Vec<Vec<CodeRef>> {
        self.story
            .findings
            .iter()
            .map(|finding| {
                self.view
                    .findings
                    .iter()
                    .find(|mapped| mapped.id == finding.id)
                    .map_or_else(|| finding.code.clone(), |mapped| mapped.code.clone())
            })
            .collect()
    }

    /// "lines 12\u{2013}18" from the first ref of a finding that has lines; the path when
    /// that ref is a whole file; `None` without refs.
    pub(crate) fn finding_range(&self, index: usize) -> Option<String> {
        let refs = self.finding_code(index);
        let with_lines = refs.iter().find_map(|code| code.lines);

        if let Some([first, last]) = with_lines {
            return Some(if first == last {
                format!("line {first}")
            } else {
                format!("lines {first}\u{2013}{last}")
            });
        }

        refs.first().map(|code| code.path.clone())
    }

    /// The new-side line ranges of the step's findings on a block: the refs with the
    /// block's path. A ref without lines covers the whole block.
    pub(crate) fn finding_lines(&self, step: usize, block: usize) -> &[(u32, u32)] {
        self.finding_lines
            .get(step)
            .and_then(|blocks| blocks.get(block))
            .map_or(&[], Vec::as_slice)
    }

    fn lines_of_findings(&self, step: usize, block: usize) -> Vec<(u32, u32)> {
        let Some(path) = self
            .code(step)
            .and_then(|code| code.blocks.get(block))
            .map(|block| block.path.as_str())
        else {
            return Vec::new();
        };

        self.findings_of(step)
            .iter()
            .flat_map(|index| self.finding_code(*index))
            .filter(|code| code.path == path)
            .map(|code| {
                code.lines
                    .map_or((1, u32::MAX), |[first, last]| (first, last))
            })
            .collect()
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

        let stale = if self.flow_has_stale(flow) {
            ", out of date"
        } else {
            ""
        };

        format!("{title}, {done} of {size} reviewed{stale}")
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

    /// A line of the step's code changed since the story's commit.
    pub(crate) fn is_stale(&self, index: usize) -> bool {
        self.code(index).is_some_and(|code| code.stale)
    }

    /// The steps that are out of date.
    pub(crate) fn stale_count(&self) -> usize {
        self.view.steps.iter().filter(|code| code.stale).count()
    }

    /// The flow has a step that is out of date.
    pub(crate) fn flow_has_stale(&self, flow: usize) -> bool {
        self.flow_steps(flow).any(|step| self.is_stale(step))
    }

    /// The files with changed lines that no step and no other change covers.
    pub(crate) fn not_in_story_files(&self) -> &[NotInStory] {
        &self.view.not_in_story
    }

    /// The tag of a file that the story leaves out.
    pub(crate) fn not_in_story_reason(&self, path: &str) -> Option<&'static str> {
        self.view
            .not_in_story
            .iter()
            .any(|file| file.path == path)
            .then_some("Not in story")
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

    /// The first seven characters of the commit the code is shown at.
    pub(crate) fn short_head(&self) -> &str {
        let head = self.view.head.as_str();

        head.get(..7).unwrap_or(head)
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
    use swarm_protocol::story::{CodeRef, Flow, Lane, OtherChange};
    use swarm_protocol::{FindingCode, StoryBlock};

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
            stale: false,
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
            findings: vec![
                finding("s1", None, &[]),
                finding("x3", Some("b2"), &[("b.rs", Some([6, 7]))]),
                finding(
                    "x1",
                    Some("a1"),
                    &[("a.rs", Some([12, 14])), ("c.rs", Some([1, 2]))],
                ),
                finding("x2", Some("a1"), &[("a.rs", None)]),
                finding("s2", None, &[("d.rs", Some([5, 5]))]),
            ],
        };

        let findings = story
            .findings
            .iter()
            .map(|finding| FindingCode {
                id: finding.id.clone(),
                code: finding.code.clone(),
            })
            .collect();

        Rc::new(StoryView {
            task: TaskId(1),
            commit: "abc".to_owned(),
            head: "abc".to_owned(),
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
            not_in_story: Vec::new(),
            findings,
            marks: Vec::new(),
            dismissed: Vec::new(),
        })
    }

    fn finding(id: &str, step: Option<&str>, code: &[(&str, Option<[u32; 2]>)]) -> Finding {
        Finding {
            id: id.to_owned(),
            title: format!("Title of {id}"),
            body: String::new(),
            step: step.map(str::to_owned),
            code: code
                .iter()
                .map(|(path, lines)| CodeRef {
                    path: (*path).to_owned(),
                    lines: *lines,
                })
                .collect(),
        }
    }

    fn decided(model: &mut StoryModel, dismissed: &[&str], raised: &[&str]) {
        let strings = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect();

        model.set_decisions(Decisions {
            dismissed: strings(dismissed),
            raised: strings(raised),
        });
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

    fn save(step: &str, reviewed: bool) -> PendingSave {
        pending(step, reviewed).into()
    }

    fn dismissal(finding: &str, dismissed: bool) -> PendingDismissal {
        PendingDismissal {
            finding: finding.to_owned(),
            dismissed,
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
            "Step 2 of 2, Title of b2, App, changed, not reviewed, 1 finding"
        );
    }

    #[test]
    fn step_label_says_unchanged_reviewed_and_open() {
        let model = model();

        assert_eq!(
            model.step_label(0, true),
            "Step 1 of 3, Title of a1, App, changed, reviewed, 2 findings, open"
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

        assert_eq!(sync.pending(task), [save("a2", true), save("a1", false)]);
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

        assert_eq!(first, Some(save("a1", true)));
        assert_eq!(blocked, None);
        assert_eq!(second, Some(save("a2", true)));
    }

    #[test]
    fn a_running_save_still_counts_as_pending_for_a_read() {
        let mut sync = StorySync::default();
        let task = TaskId(1);
        sync.queue(task, pending("a1", true));
        sync.begin_save(task);
        sync.queue(task, pending("a2", true));

        assert_eq!(sync.pending(task), [save("a1", true), save("a2", true)]);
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

    #[test]
    fn findings_group_by_the_step_they_name() {
        let model = model();

        assert_eq!(model.findings_of(0), [2, 3]);
        assert_eq!(model.findings_of(4), [1]);
        assert!(model.findings_of(1).is_empty());
    }

    #[test]
    fn findings_without_a_step_belong_to_the_story() {
        assert_eq!(model().story_findings(), [0, 4]);
    }

    #[test]
    fn a_finding_is_to_decide_until_raised_or_dismissed() {
        let mut model = model();
        decided(&mut model, &["x1"], &["x2"]);

        assert_eq!(model.finding_state(2), FindingState::Dismissed);
        assert_eq!(model.finding_state(3), FindingState::Raised);
        assert_eq!(model.finding_state(1), FindingState::ToDecide);
    }

    #[test]
    fn raised_wins_over_dismissed() {
        let mut model = model();
        decided(&mut model, &["x1"], &["x1"]);

        assert_eq!(model.finding_state(2), FindingState::Raised);
    }

    #[test]
    fn to_decide_lists_step_findings_in_step_order_then_story_findings() {
        let mut model = model();
        assert_eq!(model.to_decide(), [2, 3, 1, 0, 4]);

        decided(&mut model, &["x2"], &["x3"]);

        assert_eq!(model.to_decide(), [2, 0, 4]);
    }

    #[test]
    fn next_to_decide_starts_at_the_first_without_a_place() {
        assert_eq!(model().next_to_decide(None), Some(2));
    }

    #[test]
    fn next_to_decide_goes_on_after_the_finding() {
        let model = model();

        assert_eq!(model.next_to_decide(Some(2)), Some(3));
        assert_eq!(model.next_to_decide(Some(1)), Some(0));
    }

    #[test]
    fn next_to_decide_wraps_round_and_skips_decided_findings() {
        let mut model = model();
        decided(&mut model, &["s2"], &["x3"]);

        assert_eq!(model.next_to_decide(Some(0)), Some(2));
    }

    #[test]
    fn next_to_decide_is_none_when_all_are_decided() {
        let mut model = model();
        decided(&mut model, &["s1", "x3", "x1", "x2", "s2"], &[]);

        assert_eq!(model.next_to_decide(None), None);
    }

    #[test]
    fn the_last_finding_through_a_step_is_the_last_one_up_to_it() {
        let model = model();

        assert_eq!(model.last_finding_through(0), Some(3));
        assert_eq!(model.last_finding_through(3), Some(3));
        assert_eq!(model.last_finding_through(4), Some(1));
    }

    #[test]
    fn finding_lines_are_the_refs_on_the_path_of_the_block() {
        let model = model();

        assert_eq!(model.finding_lines(0, 0), [(12, 14), (1, u32::MAX)]);
        assert_eq!(model.finding_lines(4, 0), [(6, 7)]);
    }

    #[test]
    fn finding_lines_are_empty_for_a_step_without_findings() {
        assert!(model().finding_lines(1, 0).is_empty());
    }

    #[test]
    fn finding_lines_are_empty_for_a_missing_block() {
        assert!(model().finding_lines(0, 5).is_empty());
    }

    #[test]
    fn a_finding_range_names_the_lines_of_its_first_ref_that_has_lines() {
        let model = model();

        assert_eq!(
            model.finding_range(2).as_deref(),
            Some("lines 12\u{2013}14")
        );
        assert_eq!(model.finding_range(4).as_deref(), Some("line 5"));
    }

    #[test]
    fn a_finding_range_is_the_path_for_a_whole_file_and_none_without_refs() {
        let model = model();

        assert_eq!(model.finding_range(3).as_deref(), Some("a.rs"));
        assert_eq!(model.finding_range(0), None);
    }

    #[test]
    fn a_finding_place_names_the_step_and_its_flow_or_the_story() {
        let model = model();

        assert_eq!(model.finding_place(2), "Step 1 \u{b7} A");
        assert_eq!(model.finding_place(1), "Step 2 \u{b7} B");
        assert_eq!(model.finding_place(0), "Story");
    }

    #[test]
    fn a_finding_label_says_where_it_stands() {
        let mut model = model();
        decided(&mut model, &["x1"], &["x2"]);

        assert_eq!(model.finding_label(1), "Finding, to decide");
        assert_eq!(model.finding_label(3), "Finding, raised");
        assert_eq!(model.finding_label(2), "Finding, not an issue");
    }

    #[test]
    fn a_decide_label_counts_the_list_and_names_the_place() {
        assert_eq!(
            model().decide_label(1, 5, 3),
            "Finding 2 of 5, Title of x2, Step 1 \u{b7} A, to decide"
        );
    }

    #[test]
    fn a_step_with_findings_counts_them_in_its_label() {
        let model = model();

        assert_eq!(model.finding_count(0).as_deref(), Some("2 findings"));
        assert_eq!(model.finding_count(4).as_deref(), Some("1 finding"));
        assert_eq!(model.finding_count(1), None);
        assert_eq!(
            model.step_label(4, true),
            "Step 2 of 2, Title of b2, App, changed, not reviewed, 1 finding, open"
        );
    }

    #[test]
    fn a_comment_that_names_a_finding_raises_it() {
        let comments = [comment_with(Some("x1")), comment_with(None)];

        let decisions = Decisions::new(&["x2".to_owned()], &comments);

        assert_eq!(decisions.raised, HashSet::from(["x1".to_owned()]));
        assert_eq!(decisions.dismissed, HashSet::from(["x2".to_owned()]));
    }

    #[test]
    fn a_dismissal_sets_and_clears_the_finding_in_the_list() {
        let mut dismissed = vec!["x1".to_owned()];

        dismissal("x2", true).apply(&mut dismissed);
        let both = dismissed.clone();
        dismissal("x1", false).apply(&mut dismissed);

        assert_eq!(both, ["x1", "x2"]);
        assert_eq!(dismissed, ["x2"]);
    }

    #[test]
    fn a_queued_dismissal_replaces_an_unsent_one_of_the_same_finding() {
        let mut sync = StorySync::default();
        let task = TaskId(1);

        sync.queue(task, dismissal("x1", true));
        sync.queue(task, save("a1", true));
        sync.queue(task, dismissal("x1", false));

        assert_eq!(
            sync.pending(task),
            [save("a1", true), dismissal("x1", false).into()]
        );
    }

    #[test]
    fn a_mark_and_a_dismissal_share_one_save_at_a_time() {
        let mut sync = StorySync::default();
        let task = TaskId(1);
        sync.queue(task, save("a1", true));
        sync.queue(task, dismissal("x1", true));

        let first = sync.begin_save(task);
        let blocked = sync.begin_save(task);
        sync.end_save(task, false);
        let second = sync.begin_save(task);

        assert_eq!(first, Some(save("a1", true)));
        assert_eq!(blocked, None);
        assert_eq!(second, Some(dismissal("x1", true).into()));
    }

    /// The model of the test story with the steps `stale` out of date and files left out.
    fn stale_model(stale: &[&str], left_out: &[&str]) -> StoryModel {
        let mut view = (*view()).clone();

        view.head = "def4567890".to_owned();
        for code in &mut view.steps {
            code.stale = stale.contains(&code.id.as_str());
        }
        view.not_in_story = left_out
            .iter()
            .map(|path| NotInStory {
                path: (*path).to_owned(),
                lines: vec![(1, 2)],
            })
            .collect();

        StoryModel::new(Rc::new(view), &marks()).expect("the story matches")
    }

    #[test]
    fn a_step_is_stale_when_its_code_says_so() {
        let model = stale_model(&["a2"], &[]);

        assert!(model.is_stale(1));
        assert!(!model.is_stale(0));
        assert!(!model.is_stale(9));
    }

    #[test]
    fn the_stale_steps_are_counted_over_every_flow() {
        assert_eq!(stale_model(&["a2", "b1"], &[]).stale_count(), 2);
        assert_eq!(model().stale_count(), 0);
    }

    #[test]
    fn a_flow_has_stale_when_one_of_its_steps_is() {
        let model = stale_model(&["b1"], &[]);

        assert!(!model.flow_has_stale(0));
        assert!(model.flow_has_stale(1));
        assert!(!model.flow_has_stale(7));
    }

    #[test]
    fn a_stale_step_label_ends_with_out_of_date() {
        let model = stale_model(&["a3"], &[]);

        assert_eq!(
            model.step_label(2, true),
            "Step 3 of 3, Title of a3, Store, unchanged, not reviewed, open, out of date"
        );
        assert!(!model.step_label(0, false).ends_with("out of date"));
    }

    #[test]
    fn a_flow_label_with_a_stale_step_ends_with_out_of_date() {
        let model = stale_model(&["a1"], &[]);

        assert_eq!(model.flow_label(0), "A, 1 of 3 reviewed, out of date");
        assert_eq!(model.flow_label(1), "B, 0 of 2 reviewed");
    }

    #[test]
    fn a_file_left_out_of_the_story_has_the_not_in_story_reason() {
        let model = stale_model(&[], &["d.rs", "e.rs"]);

        assert_eq!(model.not_in_story_files().len(), 2);
        assert_eq!(model.not_in_story_reason("e.rs"), Some("Not in story"));
        assert_eq!(model.not_in_story_reason("a.rs"), None);
    }

    #[test]
    fn the_short_head_is_seven_characters() {
        assert_eq!(stale_model(&[], &[]).short_head(), "def4567");
    }

    #[test]
    fn finding_refs_come_from_the_ones_the_daemon_mapped() {
        let mut view = (*view()).clone();
        view.findings[2].code[0].lines = Some([20, 22]);
        let model = StoryModel::new(Rc::new(view), &[]).expect("the story matches");

        assert_eq!(
            model.finding_range(2).as_deref(),
            Some("lines 20\u{2013}22")
        );
        assert_eq!(model.finding_lines(0, 0), [(20, 22), (1, u32::MAX)]);
    }

    #[test]
    fn a_new_merged_diff_reads_a_loaded_story_again() {
        let mut sync = StorySync::default();
        sync.asked.insert(TaskId(1));
        sync.loaded.insert(TaskId(1));

        assert!(sync.changed(TaskId(1)));
        assert!(!sync.again.contains(&TaskId(1)));
    }

    #[test]
    fn a_new_merged_diff_during_a_read_queues_one_more_read() {
        let mut sync = StorySync::default();
        sync.asked.insert(TaskId(1));

        assert!(!sync.changed(TaskId(1)));
        assert!(sync.again.contains(&TaskId(1)));
    }

    #[test]
    fn a_new_merged_diff_does_not_read_a_story_nobody_asked_for() {
        let mut sync = StorySync::default();

        assert!(!sync.changed(TaskId(1)));
        assert!(sync.again.is_empty());
    }

    fn comment_with(finding: Option<&str>) -> ReviewComment {
        ReviewComment {
            id: swarm_protocol::CommentId(1),
            task: TaskId(1),
            parent: None,
            source: swarm_protocol::ReviewSource::Merged,
            anchor: swarm_protocol::CommentAnchor::Step(swarm_protocol::StepAnchor {
                step: None,
                title: String::new(),
                code: Vec::new(),
                finding: finding.map(str::to_owned),
            }),
            body: String::new(),
            state: swarm_protocol::CommentState::Pending,
            to: None,
            outdated: false,
            created_at: 0,
            sent_at: None,
            delivered_at: None,
        }
    }
}
