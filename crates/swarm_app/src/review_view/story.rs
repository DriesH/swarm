//! The Story mode of Review: the left column, the Overview page, and the flow page with its
//! steps on the lane rail.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;

use gpui::{
    AnyElement, ClickEvent, Context, Div, FocusHandle, FontWeight, ListState, Pixels, Role,
    ScrollHandle, SharedString, Stateful, Window, div, list, px,
};
use swarm_protocol::{
    CommentAnchor, DiffLineKind, DiffSide, FileChange, LineAnchor, ReviewComment, ReviewSource,
    StepAnchor, StoryMark,
};
use swarm_ui::fonts::MONO_FONT;
use swarm_ui::prelude::*;
use swarm_ui::roving::RovingGrid;
use swarm_ui::styles::focus_ring;
use swarm_ui::{AgentStatus, LaneRail, Scrollbar, StatusRing, ThemeColors, lane_rail_width};

use super::{NAV_WIDTH, ReviewInput, ReviewView, cursor_ring, progress_meter, update_workspace};
use crate::actions::{
    CommentOnStep, NextFlow, NextLine, PreviousFlow, PreviousLine, REVIEW_STORY_CONTEXT, ToggleStep,
};
use crate::markdown::{self, Markdown};
use crate::model::TaskId;
use crate::review_model::{hunk_anchor, plural, side_of};
use crate::story_model::{Decisions, Refresh, StoryModel};
use swarm_ui::a11y::{A11yFlags, WithA11yFlags, accessible};

mod code;
mod overview;

use code::{item_bottom, item_top};

/// Space left and right of the page.
const PAGE_PADDING: f32 = 28.;
/// The column of line numbers in a code block.
const NUMBER_COLUMN: f32 = 52.;
/// The bar at the left edge of a changed line.
const CHANGED_BAR: f32 = 3.;
/// Space between a step's number and its text: the number column and its gap.
const NUMBER_INDENT: f32 = 30.;
const TEXT_WIDTH: f32 = 760.;
const SHOW_LABELS: [&str; 2] = ["Story", "Files"];

/// What Review shows for a task that has a story.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Story,
    Files,
}

/// The page of the story that is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Page {
    Overview,
    Flow(usize),
    /// The comments on steps that left the story.
    Outdated,
}

/// A row of the code of a step: its block, hunk and line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StoryLine {
    step: usize,
    block: usize,
    hunk: usize,
    line: usize,
}

/// The comments the page shows, and where the comment box is open.
#[derive(Clone, Default)]
pub(super) struct Notes {
    comments: Rc<[ReviewComment]>,
    open: Option<CommentAnchor>,
}

impl Notes {
    /// The root comments made on Merged, which the story shows.
    fn roots(&self) -> impl Iterator<Item = (usize, &ReviewComment)> {
        self.comments.iter().enumerate().filter(|(_, comment)| {
            comment.parent.is_none() && comment.source == ReviewSource::Merged
        })
    }

    /// The line comments on a row of a block, as indexes into the comments.
    fn on_line(&self, path: &str, side: DiffSide, number: u32) -> Vec<usize> {
        self.roots()
            .filter(|(_, comment)| {
                !comment.outdated
                    && comment.anchor.line().is_some_and(|anchor| {
                        anchor.path == Path::new(path)
                            && anchor.side == side
                            && anchor.line == number
                    })
            })
            .map(|(index, _)| index)
            .collect()
    }

    /// The comments on a step, or on the story for `None`.
    pub(super) fn on_step(&self, step: Option<&str>) -> Vec<usize> {
        self.roots()
            .filter(|(_, comment)| {
                !comment.outdated
                    && comment
                        .anchor
                        .step()
                        .is_some_and(|anchor| anchor.step.as_deref() == step)
            })
            .map(|(index, _)| index)
            .collect()
    }

    /// The comments on steps that the story lost.
    pub(super) fn outdated(&self) -> Vec<usize> {
        self.roots()
            .filter(|(_, comment)| {
                comment.outdated
                    && comment
                        .anchor
                        .step()
                        .is_some_and(|anchor| anchor.step.is_some())
            })
            .map(|(index, _)| index)
            .collect()
    }

    /// The box is open on this row.
    fn box_on_line(&self, path: &str, side: DiffSide, number: u32, text: &str) -> bool {
        self.open
            .as_ref()
            .and_then(CommentAnchor::line)
            .is_some_and(|anchor| {
                anchor.path == Path::new(path)
                    && anchor.side == side
                    && anchor.line == number
                    && anchor.text == text
            })
    }

    /// The box is open on this step, or on the story for `None`.
    pub(super) fn box_on_step(&self, step: Option<&str>) -> bool {
        self.open
            .as_ref()
            .and_then(CommentAnchor::step)
            .is_some_and(|anchor| anchor.step.as_deref() == step)
    }
}

/// Where the user stands in the story of one task.
struct TaskStory {
    mode: Mode,
    /// The user picked the mode. The first story then does not switch it.
    picked: bool,
    page: Page,
    /// An index into the steps of the story.
    selected: usize,
    /// At most one step is open.
    open: Option<usize>,
    /// The row of the open step's code that the line keys stand on.
    cursor: Option<StoryLine>,
    /// The folded blocks the user opened with Show, as (step, block).
    shown: HashSet<(usize, usize)>,
    /// The dismissed findings the user opened with Show, as indexes into the findings.
    shown_findings: HashSet<usize>,
    /// The story finding that is open on Overview.
    open_finding: Option<usize>,
    /// The To decide list shows every row.
    all_decide: bool,
    /// The story these belong to. Another story clears `shown` and the findings.
    seen: Option<Rc<swarm_protocol::StoryView>>,
}

/// The note a block shows in place of rows, or after them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlockNote {
    Binary,
    Mode(u32, u32),
    Deleted,
    Cut,
}

/// One row of the flow page's list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Item {
    Header,
    Step(usize),
    What(usize),
    /// A finding of the step: an index into the findings of the story.
    Finding {
        step: usize,
        finding: usize,
    },
    CodeCaption(usize),
    BlockHeader {
        step: usize,
        block: usize,
    },
    Hunk {
        step: usize,
        block: usize,
        hunk: usize,
    },
    Line {
        step: usize,
        block: usize,
        hunk: usize,
        line: usize,
        old: u32,
        new: u32,
    },
    Note {
        step: usize,
        block: usize,
        note: BlockNote,
    },
    BlockEnd(usize),
    Folded {
        step: usize,
        block: usize,
        other: usize,
    },
    TestsCaption(usize),
    Test {
        step: usize,
        test: usize,
    },
    /// A line comment under its row; `comment` indexes the comments of the input.
    Thread {
        step: usize,
        comment: usize,
    },
    /// The comment box under its row.
    Composer(usize),
    CommentsCaption(usize),
    /// A step comment.
    StepThread {
        step: usize,
        comment: usize,
    },
    StepComposer(usize),
    Actions(usize),
}

impl Item {
    /// The step the item belongs to; `None` for the page header.
    fn step(self) -> Option<usize> {
        match self {
            Self::Header => None,
            Self::Step(step)
            | Self::What(step)
            | Self::CodeCaption(step)
            | Self::BlockEnd(step)
            | Self::TestsCaption(step)
            | Self::Composer(step)
            | Self::CommentsCaption(step)
            | Self::StepComposer(step)
            | Self::Actions(step)
            | Self::BlockHeader { step, .. }
            | Self::Finding { step, .. }
            | Self::Hunk { step, .. }
            | Self::Line { step, .. }
            | Self::Note { step, .. }
            | Self::Folded { step, .. }
            | Self::Test { step, .. }
            | Self::Thread { step, .. }
            | Self::StepThread { step, .. } => Some(step),
        }
    }

    /// Comments, the comment box and findings can change height without the item changing.
    fn is_live(self) -> bool {
        matches!(
            self,
            Self::Finding { .. }
                | Self::Thread { .. }
                | Self::Composer(_)
                | Self::StepThread { .. }
                | Self::StepComposer(_)
        )
    }
}

/// The parsed Markdown of a story, by place, so it is parsed once per posted story.
#[derive(Default)]
struct Parsed {
    json: String,
    overview: Option<Rc<Markdown>>,
    summaries: Vec<Rc<Markdown>>,
    whats: Vec<Rc<Markdown>>,
    /// The bodies of the findings.
    findings: Vec<Rc<Markdown>>,
}

impl Parsed {
    fn refresh(&mut self, model: Option<&StoryModel>) {
        let Some(model) = model else {
            *self = Self::default();
            return;
        };
        if self.json == model.view.json && self.overview.is_some() {
            return;
        }

        let parse = |text: &str| Rc::new(markdown::parse(text));

        self.json.clone_from(&model.view.json);
        self.overview = Some(parse(&model.story.overview));
        self.summaries = model
            .story
            .flows
            .iter()
            .map(|flow| parse(&flow.summary))
            .collect();
        self.whats = (0..model.steps.len())
            .map(|index| parse(model.step(index).map_or("", |step| step.what.as_str())))
            .collect();
        self.findings = model
            .story
            .findings
            .iter()
            .map(|finding| parse(&finding.body))
            .collect();
    }
}

/// The Story mode of the view.
pub(super) struct StoryState {
    task: Option<TaskId>,
    seen: Option<Rc<swarm_protocol::StoryView>>,
    marks: Rc<[StoryMark]>,
    model: Option<Rc<StoryModel>>,
    parsed: Parsed,
    tasks: HashMap<TaskId, TaskStory>,
    items: Rc<[Item]>,
    list: ListState,
    /// The steps list is one stop for Tab, and the j, k, o, [ and ] keys work inside it.
    focus: FocusHandle,
    /// The dots of the flow map on Overview, one Tab stop.
    grid: RovingGrid,
    /// The sideways scroll of the flow map.
    map_scroll: ScrollHandle,
    /// The dot the map last scrolled into view.
    revealed: Option<(usize, usize)>,
    /// The focus of the flow titles of the map, one Tab stop each.
    titles: Vec<FocusHandle>,
    /// The flow title that the map last scrolled back for.
    title_revealed: Option<usize>,
}

impl StoryState {
    pub(super) fn new(cx: &mut Context<ReviewView>) -> Self {
        Self {
            task: None,
            seen: None,
            marks: Rc::from([]),
            model: None,
            parsed: Parsed::default(),
            tasks: HashMap::new(),
            items: Rc::from([]),
            list: ListState::new(0, gpui::ListAlignment::Top, px(400.)),
            focus: cx.focus_handle().tab_stop(true),
            grid: RovingGrid::new(),
            map_scroll: ScrollHandle::new(),
            revealed: None,
            titles: Vec::new(),
            title_revealed: None,
        }
    }

    /// Takes what the workspace shows now. A new story is parsed again, and the steps list
    /// keeps its place. A new check only works out the reviewed steps again.
    pub(super) fn sync(&mut self, input: &ReviewInput, notes: &Notes) {
        let task_changed = self.task != Some(input.task);
        let story_changed = task_changed || self.seen != input.story;
        let marks_changed = story_changed || self.marks != input.story_marks;

        if story_changed {
            let model = input.story.clone().and_then(|view| {
                StoryModel::new(view, &input.story_marks)
                    .inspect_err(|error| log::warn!("cannot show the review story: {error}"))
                    .ok()
            });

            self.task = Some(input.task);
            self.seen.clone_from(&input.story);
            self.model = model.map(Rc::new);
            self.parsed.refresh(self.model.as_deref());
        } else if marks_changed && let Some(model) = self.model.as_mut() {
            Rc::make_mut(model).set_marks(&input.story_marks);
        }
        if marks_changed {
            self.marks.clone_from(&input.story_marks);
        }
        if let Some(model) = self.model.as_mut() {
            let decisions = Decisions::new(&input.story_dismissed, &input.comments);

            if *model.decisions() != decisions {
                Rc::make_mut(model).set_decisions(decisions);
            }
        }

        // The mode is picked once, when the Merged diff and the story read are both known.
        let fingerprint = input.diff.as_ref().map(|diff| diff.fingerprint);
        let fresh = !self.tasks.contains_key(&input.task)
            && input.source == ReviewSource::Merged
            && fingerprint.is_some()
            && input.story_read;
        if fresh {
            let current = self
                .model
                .as_ref()
                .is_some_and(|model| model.is_current(fingerprint));

            self.tasks.insert(
                input.task,
                TaskStory {
                    mode: if current { Mode::Story } else { Mode::Files },
                    picked: false,
                    page: Page::Overview,
                    selected: 0,
                    open: None,
                    cursor: None,
                    shown: HashSet::new(),
                    shown_findings: HashSet::new(),
                    open_finding: None,
                    all_decide: false,
                    seen: input.story.clone(),
                },
            );
        }

        let Some(model) = self.model.clone() else {
            if story_changed {
                self.set_items(Vec::new(), true);
            }
            return;
        };
        let Some(state) = self.tasks.get_mut(&input.task) else {
            return;
        };

        let new_story = state.seen != input.story;
        if new_story {
            let first = state.seen.is_none();
            let current = input.source == ReviewSource::Merged
                && fingerprint.is_some()
                && model.is_current(fingerprint);

            if first && current && !state.picked && notes.open.is_none() {
                state.mode = Mode::Story;
                state.page = Page::Overview;
            }

            state.shown.clear();
            state.shown_findings.clear();
            state.open_finding = None;
            state.all_decide = false;
            state.seen.clone_from(&input.story);
        }

        if story_changed || fresh {
            clamp(state, &model);
        }
        settle(state, notes);

        let items = build_items(&model, state, notes);
        self.set_items(items, fresh || task_changed || self.items.is_empty());
    }

    /// The story is shown instead of the files.
    fn shows(&self, task: TaskId) -> bool {
        self.model.is_some() && self.tasks.get(&task).is_some_and(|s| s.mode == Mode::Story)
    }

    /// The task has a story to show, so the Show switch is there.
    fn available(&self, task: TaskId) -> bool {
        self.model.is_some() && self.tasks.contains_key(&task)
    }

    pub(super) fn set_mode(&mut self, task: TaskId, mode: Mode) {
        if let Some(state) = self.tasks.get_mut(&task) {
            state.mode = mode;
            state.picked = true;
        }
    }

    /// The user worked in the view of the task, so the first story does not switch it.
    pub(super) fn pick(&mut self, task: TaskId) {
        if let Some(state) = self.tasks.get_mut(&task) {
            state.picked = true;
        }
    }

    /// Replaces the items. Items that did not change keep their measured height and the
    /// scroll place; `reset` starts at the top.
    fn set_items(&mut self, items: Vec<Item>, reset: bool) {
        if reset {
            self.items = items.into();
            self.list.reset(self.items.len());
            return;
        }

        let old = Rc::clone(&self.items);
        let before = old.iter().zip(&items).take_while(|(a, b)| a == b).count();
        let after = old[before..]
            .iter()
            .rev()
            .zip(items[before..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let replaced = before..items.len() - after;

        if !replaced.is_empty() || old.len() != items.len() {
            self.list.splice(before..old.len() - after, replaced.len());
        }

        // Kept live items can change height without changing themselves.
        for (index, item) in items.iter().enumerate() {
            if item.is_live() && !replaced.contains(&index) {
                self.list.remeasure_items(index..index + 1);
            }
        }

        self.items = items.into();
    }

    fn position_of(&self, item: Item) -> Option<usize> {
        self.items.iter().position(|candidate| *candidate == item)
    }
}

/// Puts a changed story's state back inside it.
fn clamp(state: &mut TaskStory, model: &StoryModel) {
    let steps = model.steps.len();

    if let Page::Flow(flow) = state.page
        && flow >= model.flows.len()
    {
        state.page = Page::Overview;
    }

    state.selected = state.selected.min(steps.saturating_sub(1));
    state.open = state.open.filter(|step| *step < steps);

    if let Page::Flow(flow) = state.page {
        let range = model.flow_steps(flow);

        if !range.contains(&state.selected) {
            state.selected = range.start;
        }
        state.open = state.open.filter(|step| range.contains(step));
    }
}

/// Drops what the notes no longer hold: the Outdated page without comments, and a line
/// cursor outside the open step.
fn settle(state: &mut TaskStory, notes: &Notes) {
    if state.page == Page::Outdated && notes.outdated().is_empty() {
        state.page = Page::Overview;
    }

    state.cursor = state
        .cursor
        .filter(|cursor| state.open == Some(cursor.step));
}

/// The items of the page: nothing on Overview, else the header, the steps and the content
/// of the open step.
fn build_items(model: &StoryModel, state: &TaskStory, notes: &Notes) -> Vec<Item> {
    let Page::Flow(flow) = state.page else {
        return Vec::new();
    };
    let mut items = vec![Item::Header];

    for step in model.flow_steps(flow) {
        items.push(Item::Step(step));

        if state.open == Some(step) {
            open_items(model, state, step, notes, &mut items);
        }
    }

    items
}

fn open_items(
    model: &StoryModel,
    state: &TaskStory,
    step: usize,
    notes: &Notes,
    items: &mut Vec<Item>,
) {
    let Some(data) = model.step(step) else {
        return;
    };

    if !data.what.trim().is_empty() {
        items.push(Item::What(step));
    }
    items.extend(model.findings_of(step).iter().map(|finding| Item::Finding {
        step,
        finding: *finding,
    }));

    let Some(code) = model.code(step) else {
        return;
    };
    if !code.blocks.is_empty() {
        items.push(Item::CodeCaption(step));
    }

    let mut boxed = false;

    for (block, data) in code.blocks.iter().enumerate() {
        let other = model.reviewed_elsewhere(step, block);

        if let Some(other) = other
            && !state.shown.contains(&(step, block))
        {
            items.push(Item::Folded { step, block, other });
            continue;
        }

        items.push(Item::BlockHeader { step, block });
        block_items((step, block), data, (notes, &mut boxed), items);
        items.push(Item::BlockEnd(step));
    }

    if !data.tests.is_empty() {
        items.push(Item::TestsCaption(step));
        items.extend((0..data.tests.len()).map(|test| Item::Test { step, test }));
    }

    let threads = notes.on_step(Some(&data.id));
    let boxed = notes.box_on_step(Some(&data.id));
    if !threads.is_empty() || boxed {
        items.push(Item::CommentsCaption(step));
        items.extend(
            threads
                .into_iter()
                .map(|comment| Item::StepThread { step, comment }),
        );
        if boxed {
            items.push(Item::StepComposer(step));
        }
    }

    items.push(Item::Actions(step));
}

/// The rows of a block, each followed by the comments on it and by the comment box when
/// it is open there. `boxed` tells that the box already has its place in the step.
fn block_items(
    (step, block): (usize, usize),
    data: &swarm_protocol::StoryBlock,
    (notes, boxed): (&Notes, &mut bool),
    items: &mut Vec<Item>,
) {
    let note = |note| Item::Note { step, block, note };

    if data.binary {
        items.push(note(BlockNote::Binary));
        return;
    }
    if data.change == Some(FileChange::Deleted) {
        items.push(note(BlockNote::Deleted));
        return;
    }
    if let Some((old, new)) = data.mode_change {
        items.push(note(BlockNote::Mode(old, new)));
    }

    for (hunk, rows) in data.hunks.iter().enumerate() {
        if hunk > 0 {
            items.push(Item::Hunk { step, block, hunk });
        }

        let (mut old, mut new) = (rows.old_start, rows.new_start);

        for (line, row) in rows.lines.iter().enumerate() {
            let numbers = match row.kind {
                DiffLineKind::Context => (old, new),
                DiffLineKind::Deleted => (old, 0),
                DiffLineKind::Added => (0, new),
                DiffLineKind::NoNewline => (0, 0),
            };

            if matches!(row.kind, DiffLineKind::Context | DiffLineKind::Deleted) {
                old += 1;
            }
            if matches!(row.kind, DiffLineKind::Context | DiffLineKind::Added) {
                new += 1;
            }

            items.push(Item::Line {
                step,
                block,
                hunk,
                line,
                old: numbers.0,
                new: numbers.1,
            });

            let Some(side) = side_of(row.kind) else {
                continue;
            };
            let number = if side == DiffSide::Old {
                numbers.0
            } else {
                numbers.1
            };

            items.extend(
                notes
                    .on_line(&data.path, side, number)
                    .into_iter()
                    .map(|comment| Item::Thread { step, comment }),
            );
            if !*boxed && notes.box_on_line(&data.path, side, number, &row.text) {
                items.push(Item::Composer(step));
                *boxed = true;
            }
        }
    }

    if data.truncated {
        items.push(note(BlockNote::Cut));
    }
}

/// The dot of a flow that has a step out of date. The flow row's label says it, so the dot
/// is hidden from assistive technology.
fn stale_dot(flow: usize, colors: &ThemeColors) -> A11yFlags<Stateful<Div>> {
    div()
        .id(("story-flow-stale", flow))
        .debug_selector(move || format!("story-flow-stale-{flow}"))
        .size(px(6.))
        .flex_none()
        .mt(px(6.))
        .rounded_full()
        .bg(colors.warn)
        .a11y_flags()
        .hidden(true)
}

fn plural_of(number: usize, one: &str, many: &str) -> String {
    plural(u32::try_from(number).unwrap_or(u32::MAX), one, many)
}

fn text(size: f32) -> Div {
    div().text_size(px(size)).line_height(gpui::relative(1.4))
}

fn mono(size: f32) -> Div {
    text(size).font_family(MONO_FONT)
}

fn caption(
    id: (&'static str, usize),
    label: impl Into<SharedString>,
    colors: &ThemeColors,
) -> Stateful<Div> {
    let label = label.into();

    text(12.)
        .id(id)
        .role(Role::Heading)
        .aria_level(3)
        .aria_label(label.clone())
        .font_weight(FontWeight::MEDIUM)
        .text_color(colors.faint)
        .child(label)
}

impl ReviewView {
    /// The focus of the Story body: where the keys of the story work.
    pub(super) fn story_focus(&self) -> &FocusHandle {
        &self.story.focus
    }

    /// The Story mode is on: a story shows in place of the files.
    pub(super) fn story_shows(&self) -> bool {
        self.task().is_some_and(|task| self.story.shows(task))
    }

    fn story_state(&self) -> Option<&TaskStory> {
        self.story.tasks.get(&self.task()?)
    }

    /// The Show switch of the header, when the task has a story.
    pub(super) fn story_switch(&self, cx: &mut Context<Self>) -> Option<SegmentedControl> {
        let task = self.task()?;
        let state = self
            .story
            .tasks
            .get(&task)
            .filter(|_| self.story.available(task))?;
        let view = cx.entity();

        Some(
            SegmentedControl::new("review-show", "Show", SHOW_LABELS)
                .selected(usize::from(state.mode == Mode::Files))
                .debug_selector(|| "review-show".to_owned())
                .on_select(move |index, _, cx| {
                    let mode = if index == 0 { Mode::Story } else { Mode::Files };

                    view.update(cx, |this, cx| this.story_set_mode(mode, cx));
                }),
        )
    }

    /// Why the story leaves a file out of its steps, for the card of the file on Merged.
    pub(super) fn story_other_reason(
        &self,
        path: &str,
        source: ReviewSource,
    ) -> Option<SharedString> {
        if source != ReviewSource::Merged {
            return None;
        }

        self.story
            .model
            .as_ref()?
            .other_reason(path)
            .map(|reason| SharedString::from(reason.to_owned()))
    }

    /// The card of the file on Merged shows the Not in story tag: the story leaves out
    /// changed lines of it.
    pub(super) fn story_not_in_story(&self, path: &str, source: ReviewSource) -> bool {
        source == ReviewSource::Merged
            && self
                .story
                .model
                .as_ref()
                .is_some_and(|model| model.not_in_story_reason(path).is_some())
    }

    pub(crate) fn story_set_mode(&mut self, mode: Mode, cx: &mut Context<Self>) {
        if let Some(task) = self.task() {
            self.story.set_mode(task, mode);
            cx.notify();
        }
    }

    /// Shows a page of the story with its second step open, for the snapshots.
    #[cfg(feature = "snapshot")]
    pub(crate) fn story_show_page(&mut self, page: Page, cx: &mut Context<Self>) {
        self.story_set_mode(Mode::Story, cx);
        self.story_open_page(page, cx);

        let second = match (page, self.story.model.as_ref()) {
            (Page::Flow(flow), Some(model)) => Some(model.flow_steps(flow).start + 1),
            _ => None,
        };
        if let Some(step) = second {
            self.story_toggle_step(step, cx);
        }

        let story_finding = match (page, self.story.model.as_ref()) {
            (Page::Overview, Some(model)) => model
                .to_decide()
                .into_iter()
                .find(|finding| model.finding_step(*finding).is_none()),
            _ => None,
        };
        if let Some(finding) = story_finding {
            self.story_toggle_finding_row(finding, cx);
        }
    }

    /// Shows a page of the story, as a click on its row in the left column does.
    #[cfg(test)]
    pub(crate) fn story_goto(&mut self, page: Page, cx: &mut Context<Self>) {
        self.story_open_page(page, cx);
    }

    #[cfg(test)]
    pub(crate) fn story_position(&self) -> Option<(Mode, Page, usize, Option<usize>)> {
        let state = self.story_state()?;

        Some((state.mode, state.page, state.selected, state.open))
    }

    /// Changes the state of the shown task and puts the items in step. The list keeps its
    /// place unless `reset`.
    fn story_update(
        &mut self,
        reset: bool,
        cx: &mut Context<Self>,
        edit: impl FnOnce(&mut TaskStory, &StoryModel),
    ) {
        let (Some(task), Some(model)) = (self.task(), self.story.model.clone()) else {
            return;
        };
        let notes = self.story_notes();
        let Some(state) = self.story.tasks.get_mut(&task) else {
            return;
        };

        edit(state, &model);
        settle(state, &notes);
        let items = build_items(&model, state, &notes);

        self.story.set_items(items, reset);
        cx.notify();
    }

    /// The comments and the comment box, which the items hold places for.
    pub(super) fn story_notes(&self) -> Notes {
        Notes {
            comments: self
                .input
                .as_ref()
                .map_or_else(|| Rc::from([]), |input| Rc::clone(&input.comments)),
            open: self.open_anchor().cloned(),
        }
    }

    /// Puts the items in step with the comments and the comment box, which changed. The
    /// list keeps its place.
    pub(super) fn story_refresh(&mut self) {
        let (Some(task), Some(model)) = (self.task(), self.story.model.clone()) else {
            return;
        };
        let notes = self.story_notes();
        let Some(state) = self.story.tasks.get_mut(&task) else {
            return;
        };

        settle(state, &notes);
        let items = build_items(&model, state, &notes);

        self.story.set_items(items, false);
    }

    /// Scrolls the steps list to the comment box of the open step.
    pub(super) fn story_reveal_composer(&self) {
        let position = self
            .story
            .items
            .iter()
            .position(|item| matches!(item, Item::Composer(_) | Item::StepComposer(_)));

        if let Some(position) = position {
            self.story.list.scroll_to_reveal_item(position);
        }
    }

    /// Shows a page. A flow starts with its first step selected and nothing open.
    fn story_open_page(&mut self, page: Page, cx: &mut Context<Self>) {
        self.story_update(true, cx, |state, model| {
            if state.page == page {
                return;
            }

            state.page = page;
            state.open = None;
            if let Page::Flow(flow) = page {
                state.selected = model.flow_steps(flow).start;
            }
        });
    }

    /// `[` and `]`.
    pub(super) fn story_step_flow(&mut self, step: isize, cx: &mut Context<Self>) {
        let Some(Page::Flow(flow)) = self.story_state().map(|state| state.page) else {
            return;
        };
        let Some(count) = self.story.model.as_ref().map(|model| model.flows.len()) else {
            return;
        };
        let target = flow.saturating_add_signed(step);

        if target < count && target != flow {
            self.story_open_page(Page::Flow(target), cx);
        }
    }

    /// `j` and `k`: the next or previous step of the flow, which stops at its ends.
    pub(super) fn story_move(&mut self, step: isize, cx: &mut Context<Self>) {
        self.story_update(false, cx, |state, model| {
            let Page::Flow(flow) = state.page else {
                return;
            };
            let range = model.flow_steps(flow);
            let Some(last) = range.end.checked_sub(1) else {
                return;
            };

            state.selected = state
                .selected
                .saturating_add_signed(step)
                .clamp(range.start, last);
        });

        self.story_reveal_selected();
    }

    fn story_select(&mut self, step: usize, cx: &mut Context<Self>) {
        self.story_update(false, cx, |state, _| state.selected = step);
    }

    /// `o`: opens the selected step, or closes it. Opening one closes the other.
    pub(super) fn story_toggle_open(&mut self, cx: &mut Context<Self>) {
        let Some(selected) = self.story_state().map(|state| state.selected) else {
            return;
        };

        self.story_toggle_step(selected, cx);
    }

    fn story_toggle_step(&mut self, step: usize, cx: &mut Context<Self>) {
        self.story_update(false, cx, |state, _| {
            if !matches!(state.page, Page::Flow(_)) {
                return;
            }

            state.selected = step;
            state.open = if state.open == Some(step) {
                None
            } else {
                Some(step)
            };
        });

        self.story_reveal_selected();
    }

    fn story_reveal_selected(&self) {
        let Some(selected) = self.story_state().map(|state| state.selected) else {
            return;
        };

        if let Some(position) = self.story.position_of(Item::Step(selected)) {
            self.story.list.scroll_to_reveal_item(position);
        }
    }

    fn story_show_block(&mut self, step: usize, block: usize, cx: &mut Context<Self>) {
        self.story_update(false, cx, |state, _| {
            state.shown.insert((step, block));
        });
    }

    /// Shows or folds the full card of a dismissed finding.
    fn story_show_finding_card(&mut self, finding: usize, shown: bool, cx: &mut Context<Self>) {
        self.story_update(false, cx, |state, _| {
            if shown {
                state.shown_findings.insert(finding);
            } else {
                state.shown_findings.remove(&finding);
            }
        });
    }

    /// Marks a finding as not an issue, or takes the mark back. The workspace keeps it.
    fn story_set_dismissed(&mut self, finding: usize, dismissed: bool, cx: &mut Context<Self>) {
        let (Some(task), Some(model)) = (self.task(), self.story.model.as_ref()) else {
            return;
        };
        let Some(id) = model.finding(finding).map(|data| data.id.clone()) else {
            return;
        };

        // The card goes back to its folded or full state with the change.
        self.story_show_finding_card(finding, false, cx);
        update_workspace(&self.workspace, cx, move |workspace, cx| {
            workspace.set_finding_dismissed(task, id, dismissed, cx);
        });
    }

    /// Raise it: opens the comment box with the finding's text, on its step or on the story.
    fn story_raise_finding(&mut self, finding: usize, cx: &mut Context<Self>) {
        let Some(model) = self.story.model.clone() else {
            return;
        };
        let Some(data) = model.finding(finding) else {
            return;
        };
        let step = model.finding_step(finding);
        let (id, title) = match step.and_then(|step| model.step(step)) {
            Some(step) => (Some(step.id.clone()), step.title.clone()),
            None => (None, model.story.title.clone()),
        };
        let code = if data.code.is_empty() {
            step.and_then(|step| model.step(step))
                .map(|step| step.code.clone())
                .unwrap_or_default()
        } else {
            model
                .finding_code(finding)
                .iter()
                .map(|code| swarm_protocol::story::CodeRef {
                    path: code.path.clone(),
                    lines: code.lines,
                })
                .collect()
        };
        let anchor = StepAnchor {
            step: id,
            title,
            code,
            finding: Some(data.id.clone()),
        };
        let text = format!("{}\n\n{}", data.title, data.body);

        if let Some(step) = step {
            self.story_update(false, cx, |state, _| {
                state.selected = step;
                state.open = Some(step);
            });
        }
        self.open_step_composer(anchor, Some(text), cx);
    }

    /// Shows a finding: a finding of a step opens that step on its flow page, with the
    /// card in view; a finding of the story opens in place on Overview.
    pub(super) fn story_show_finding(
        &mut self,
        finding: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(model) = self.story.model.clone() else {
            return;
        };

        if let Some(step) = model.finding_step(finding) {
            let Some(at) = model.steps.get(step).copied() else {
                return;
            };

            self.story_open_page(Page::Flow(at.flow), cx);
            self.story_update(false, cx, |state, _| {
                state.selected = step;
                state.open = Some(step);
            });

            if let Some(position) = self.story.position_of(Item::Finding { step, finding }) {
                self.story.list.scroll_to_reveal_item(position);
            }
        } else {
            self.story_open_page(Page::Overview, cx);
            self.story_update(false, cx, |state, _| state.open_finding = Some(finding));
        }

        window.focus(&self.story.focus, cx);
    }

    /// A story finding's row on Overview opens or closes in place. One is open at a time.
    pub(super) fn story_toggle_finding_row(&mut self, finding: usize, cx: &mut Context<Self>) {
        self.story_update(false, cx, |state, _| {
            state.open_finding = if state.open_finding == Some(finding) {
                None
            } else {
                Some(finding)
            };
        });
    }

    /// Show N more: the To decide list shows every row.
    pub(super) fn story_show_all_decide(&mut self, cx: &mut Context<Self>) {
        self.story_update(false, cx, |state, _| state.all_decide = true);
    }

    /// The Findings row: opens the next finding to decide after where the user is.
    fn story_next_finding(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(state), Some(model)) = (self.story_state(), self.story.model.clone()) else {
            return;
        };
        let after = match state.page {
            Page::Flow(_) if state.open == Some(state.selected) => {
                model.last_finding_through(state.selected)
            }
            Page::Flow(_) => state
                .selected
                .checked_sub(1)
                .and_then(|step| model.last_finding_through(step)),
            Page::Overview => state.open_finding,
            Page::Outdated => None,
        };

        if let Some(next) = model.next_to_decide(after) {
            self.story_show_finding(next, window, cx);
        }
    }

    /// The commentable rows of the open step's code, with their place in the items.
    fn story_code_rows(&self) -> Vec<(usize, StoryLine)> {
        let (Some(state), Some(model)) = (self.story_state(), self.story.model.as_ref()) else {
            return Vec::new();
        };
        let (Page::Flow(_), Some(open)) = (state.page, state.open) else {
            return Vec::new();
        };

        self.story
            .items
            .iter()
            .enumerate()
            .filter_map(|(position, item)| {
                let Item::Line {
                    step,
                    block,
                    hunk,
                    line,
                    ..
                } = *item
                else {
                    return None;
                };
                let row = model
                    .code(step)?
                    .blocks
                    .get(block)?
                    .hunks
                    .get(hunk)?
                    .lines
                    .get(line)?;

                (step == open && row.kind != DiffLineKind::NoNewline).then_some((
                    position,
                    StoryLine {
                        step,
                        block,
                        hunk,
                        line,
                    },
                ))
            })
            .collect()
    }

    fn story_set_cursor(&mut self, line: StoryLine, cx: &mut Context<Self>) {
        if let Some(state) = self.task().and_then(|task| self.story.tasks.get_mut(&task)) {
            state.cursor = Some(line);
        }

        cx.notify();
    }

    /// ↑ and ↓: the line cursor moves through the code of the open step and stops at its
    /// ends. `false` when the step has no code to move through, so the key goes on.
    pub(super) fn story_move_line(&mut self, step: isize, cx: &mut Context<Self>) -> bool {
        let rows = self.story_code_rows();
        let Some(last) = rows.len().checked_sub(1) else {
            return false;
        };
        let current = self.story_state().and_then(|state| state.cursor);
        let at = current.and_then(|cursor| rows.iter().position(|(_, line)| *line == cursor));
        let target = at.map_or(0, |at| at.saturating_add_signed(step).min(last));

        if let Some((position, line)) = rows.get(target).copied() {
            self.story_set_cursor(line, cx);
            self.story.list.scroll_to_reveal_item(position);
        }

        true
    }

    /// `c`: opens the comment box on the line cursor, else on the first row of the open
    /// step's code.
    pub(super) fn story_comment_on_line(&mut self, cx: &mut Context<Self>) {
        let rows = self.story_code_rows();
        let cursor = self.story_state().and_then(|state| state.cursor);
        let line = cursor
            .filter(|cursor| rows.iter().any(|(_, line)| line == cursor))
            .or_else(|| rows.first().map(|(_, line)| *line));

        if let Some(line) = line {
            self.story_comment_row(line, cx);
        }
    }

    /// Puts the cursor on a row of the code and opens the comment box under it.
    fn story_comment_row(&mut self, line: StoryLine, cx: &mut Context<Self>) {
        let Some(anchor) = self.story_line_anchor(line) else {
            return;
        };

        self.story_set_cursor(line, cx);
        self.open_box(CommentAnchor::Line(anchor), None, cx);
    }

    /// The anchor of a row of a step's code. The worktree is the one of the file with the
    /// block's path in the Merged diff, else the one of its first file.
    fn story_line_anchor(&self, at: StoryLine) -> Option<LineAnchor> {
        let model = self.story.model.as_ref()?;
        let block = model.code(at.step)?.blocks.get(at.block)?;
        let hunk = block.hunks.get(at.hunk)?;
        let side = side_of(hunk.lines.get(at.line)?.kind)?;

        let path = Path::new(&block.path);
        let files = &self.diff()?.files;
        let worktree = &files
            .iter()
            .find(|file| file.path == path)
            .or_else(|| files.first())?
            .worktree;

        hunk_anchor(worktree, path, hunk, at.line, side)
    }

    /// `⇧C`: opens the comment box on the selected step, and the step with it.
    pub(super) fn story_comment_on_step(&mut self, cx: &mut Context<Self>) {
        let Some((page, selected)) = self.story_state().map(|state| (state.page, state.selected))
        else {
            return;
        };

        if matches!(page, Page::Flow(_)) {
            self.story_comment_step(selected, cx);
        }
    }

    /// Opens a step and the comment box on it.
    fn story_comment_step(&mut self, step: usize, cx: &mut Context<Self>) {
        let Some(data) = self.story.model.as_ref().and_then(|model| model.step(step)) else {
            return;
        };
        let anchor = StepAnchor {
            step: Some(data.id.clone()),
            title: data.title.clone(),
            code: data.code.clone(),
            finding: None,
        };

        self.story_update(false, cx, |state, _| {
            state.selected = step;
            state.open = Some(step);
        });
        self.open_step_composer(anchor, None, cx);
    }

    /// Opens the comment box on the story itself.
    pub(super) fn story_comment_on_story(&mut self, cx: &mut Context<Self>) {
        let Some(model) = self.story.model.as_ref() else {
            return;
        };
        let anchor = StepAnchor {
            step: None,
            title: model.story.title.clone(),
            code: Vec::new(),
            finding: None,
        };

        self.open_step_composer(anchor, None, cx);
    }

    /// `v`: flips the check of the selected step.
    pub(super) fn story_toggle_reviewed(&mut self, cx: &mut Context<Self>) {
        let (Some(state), Some(model)) = (self.story_state(), self.story.model.as_ref()) else {
            return;
        };
        if !matches!(state.page, Page::Flow(_)) {
            return;
        }
        let step = state.selected;
        let reviewed = model.is_reviewed(step);

        self.story_set_reviewed(step, !reviewed, cx);
    }

    /// Sets or clears the check of a step. The workspace keeps the mark.
    fn story_set_reviewed(&mut self, step: usize, reviewed: bool, cx: &mut Context<Self>) {
        let (Some(task), Some(model)) = (self.task(), self.story.model.as_ref()) else {
            return;
        };
        let Some(code) = model.code(step) else {
            return;
        };
        let (id, digest) = (code.id.clone(), code.digest);

        update_workspace(&self.workspace, cx, move |workspace, cx| {
            workspace.set_story_mark(task, id, digest, reviewed, cx);
        });
    }

    /// The left column.
    #[expect(
        clippy::too_many_lines,
        reason = "one flat element tree reads best in one place"
    )]
    pub(super) fn story_nav(&mut self, colors: &ThemeColors, cx: &mut Context<Self>) -> AnyElement {
        let (Some(model), Some(state)) = (self.story.model.clone(), self.story_state()) else {
            return div().into_any_element();
        };
        let page = state.page;
        let (reviewed, total) = model.progress();

        let heading = v_flex()
            .gap(px(2.))
            .px(px(8.))
            .child(
                text(14.)
                    .id("story-name")
                    .role(Role::Heading)
                    .aria_level(2)
                    .aria_label(model.story.title.clone())
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(model.story.title.clone()),
            )
            .child(
                mono(11.)
                    .text_color(colors.faint)
                    .child(format!("story \u{b7} {}", model.short_commit())),
            );

        let count = h_flex()
            .h(px(24.))
            .px(px(8.))
            .mt(px(10.))
            .child(
                text(12.)
                    .flex_1()
                    .text_color(colors.muted)
                    .child("Reviewed"),
            )
            .child(
                mono(11.)
                    .text_color(colors.faint)
                    .child(format!("{reviewed} / {total}")),
            );

        let progress = progress_meter(
            "story-progress",
            "Steps reviewed".to_owned(),
            (reviewed, total),
            colors,
        );

        let overview = Self::story_nav_row(
            "story-overview-row",
            "Overview".to_owned(),
            page == Page::Overview,
            Page::Overview,
            colors,
            cx,
        )
        .h(px(30.))
        .items_center()
        .child(
            Icon::new(IconName::File)
                .size(IconSize::Medium)
                .color(Color::Faint),
        )
        .child(text(13.).flex_1().child("Overview"));

        let findings = Self::findings_nav_row(&model, colors, cx);
        let other = Self::other_nav_row(&model, colors, cx);
        let left_out = Self::not_in_story_nav_row(&model, other.is_none(), colors, cx);

        let flows = (0..model.flows.len()).map(|flow| {
            let title = model.story.flows[flow].title.clone();
            let (done, size) = model.flow_progress(flow);
            let current = page == Page::Flow(flow);

            Self::story_nav_row(
                ("story-flow-row", flow),
                model.flow_label(flow),
                current,
                Page::Flow(flow),
                colors,
                cx,
            )
            .items_start()
            .gap(px(10.))
            .py(px(6.))
            .child(
                text(13.)
                    .flex_1()
                    .min_w_0()
                    .font_weight(if current {
                        FontWeight::MEDIUM
                    } else {
                        FontWeight::NORMAL
                    })
                    .child(title),
            )
            .children(model.flow_has_stale(flow).then(|| stale_dot(flow, colors)))
            .child(
                mono(11.)
                    .pt(px(1.))
                    .text_color(colors.faint)
                    .child(format!("{done} / {size}")),
            )
        });

        v_flex()
            .id("story-nav")
            .role(Role::Navigation)
            .aria_label("Story")
            .w(px(NAV_WIDTH))
            .flex_none()
            .h_full()
            .gap(px(2.))
            .pt(px(14.))
            .pb(px(10.))
            .border_r_1()
            .border_color(colors.line)
            .child(heading)
            .child(count)
            .child(div().px(px(8.)).child(progress))
            .child(
                div()
                    .px(px(8.))
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(overview)
                    .children(findings),
            )
            .child(
                text(12.)
                    .h(px(28.))
                    .flex()
                    .items_center()
                    .px(px(16.))
                    .mt(px(10.))
                    .text_color(colors.faint)
                    .child("Flows"),
            )
            .child(
                v_flex()
                    .id("story-flows")
                    .role(Role::List)
                    .aria_label("Flows")
                    .flex_shrink_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .gap(px(2.))
                    .px(px(8.))
                    .children(flows),
            )
            .children(other)
            .children(left_out)
            .children(self.outdated_nav_row(page == Page::Outdated, colors, cx))
            .into_any_element()
    }

    /// A row of the left column. Enter or Space opens its page.
    fn story_nav_row(
        id: impl Into<gpui::ElementId> + Clone,
        label: String,
        current: bool,
        page: Page,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        Self::nav_row_base(id, label, current, colors).on_click(cx.listener(
            move |this, _: &ClickEvent, window, cx| {
                this.story_open_page(page, cx);
                window.focus(&this.story.focus, cx);
            },
        ))
    }

    /// A row of the left column without its click.
    fn nav_row_base(
        id: impl Into<gpui::ElementId> + Clone,
        label: String,
        current: bool,
        colors: &ThemeColors,
    ) -> Stateful<Div> {
        let (active, soft, accent) = (colors.active, colors.soft, colors.accent);
        let selector: gpui::ElementId = id.clone().into();

        accessible(div().id(id), Role::Button, label)
            .debug_selector(move || format!("{selector}"))
            .aria_selected(current)
            .focusable()
            .tab_stop(true)
            .cursor_pointer()
            .flex()
            .gap(px(8.))
            .px(px(8.))
            .rounded(px(7.))
            .when(current, |row| row.bg(active))
            .hover(move |style| style.bg(if current { active } else { soft }))
            .focus_visible(move |style| focus_ring(style, accent))
    }

    /// The Findings row of the left column. `None` when the story has no findings.
    fn findings_nav_row(
        model: &StoryModel,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        let total = model.story.findings.len();
        if total == 0 {
            return None;
        }
        let open = model.to_decide().len();

        let (label, status) = if open > 0 {
            let words = format!("{open} to decide");

            (
                format!("Findings, {words}"),
                Tag::new(words).tone(TagTone::Warn).into_any_element(),
            )
        } else {
            (
                format!("Findings, {total}"),
                mono(11.)
                    .text_color(colors.faint)
                    .child(total.to_string())
                    .into_any_element(),
            )
        };

        Some(
            Self::nav_row_base("story-findings-row", label, false, colors)
                .h(px(30.))
                .items_center()
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.story_next_finding(window, cx);
                }))
                .child(
                    Icon::new(IconName::Flag)
                        .size(IconSize::XSmall)
                        .color(Color::Faint),
                )
                .child(text(13.).flex_1().child("Findings"))
                .child(status),
        )
    }

    /// The banner under the header while the story is out of date. `None` when the story
    /// is current, and on Live and in Files.
    pub(super) fn story_banner(
        &self,
        input: &ReviewInput,
        colors: &ThemeColors,
    ) -> Option<Stateful<Div>> {
        let model = self.story.model.as_ref().filter(|_| self.story_shows())?;
        let fingerprint = input.diff.as_ref()?.fingerprint;
        if model.is_current(Some(fingerprint)) || model.view.commit == model.view.head {
            return None;
        }

        let (stale, left_out) = (model.stale_count(), model.not_in_story_files().len());
        let parts = [
            (stale > 0).then(|| format!("{} out of date", plural_of(stale, "step", "steps"))),
            (left_out > 0)
                .then(|| format!("{} not in story", plural_of(left_out, "file", "files"))),
        ];
        let summary = parts.iter().flatten().cloned().collect::<Vec<_>>();
        let progress = match input.story_refresh {
            Refresh::Queued => "Refresh queued",
            Refresh::Ready => "Ready to refresh",
            Refresh::Running => "Refreshing",
        };
        let label = ["Story out of date".to_owned()]
            .into_iter()
            .chain(summary.iter().cloned())
            .chain([progress.to_owned()])
            .collect::<Vec<_>>()
            .join(", ");
        let summary = summary.join(" \u{b7} ");

        let right = match input.story_refresh {
            Refresh::Queued => h_flex()
                .gap(px(6.))
                .child(
                    Icon::new(IconName::Clock)
                        .size(IconSize::Custom(px(13.)))
                        .color(Color::Muted),
                )
                .child(text(12.).text_color(colors.muted).child("Refresh queued"))
                .into_any_element(),
            Refresh::Ready => {
                let (workspace, task) = (self.workspace.clone(), input.task);

                Button::new("story-refresh", "Refresh story")
                    .variant(ButtonVariant::Secondary)
                    .debug_selector(|| "story-refresh".to_owned())
                    .on_click(move |_, _, cx| {
                        update_workspace(&workspace, cx, move |workspace, cx| {
                            workspace.refresh_story(task, cx);
                        });
                    })
                    .into_any_element()
            }
            Refresh::Running => h_flex()
                .gap(px(7.))
                .child(StatusRing::new(AgentStatus::Working))
                .child(
                    text(12.)
                        .text_color(colors.muted)
                        .child("Refreshing\u{2026}"),
                )
                .into_any_element(),
        };

        Some(
            accessible(h_flex().id("story-stale-banner"), Role::Status, label)
                .debug_selector(|| "story-stale-banner".to_owned())
                .h(px(42.))
                .flex_none()
                .gap(px(12.))
                .pl(px(16.))
                .pr(px(12.))
                .bg(colors.warn_bg)
                .border_b_1()
                .border_color(colors.line)
                .child(
                    Icon::new(IconName::Alert)
                        .size(IconSize::Medium)
                        .color(Color::Warn),
                )
                .child(
                    text(12.5)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.warn)
                        .child("Story out of date"),
                )
                .child(mono(11.5).text_color(colors.muted).child(format!(
                    "{} \u{2192} {}",
                    model.short_commit(),
                    model.short_head()
                )))
                .children(
                    (!summary.is_empty())
                        .then(|| text(12.5).text_color(colors.muted).child(summary)),
                )
                .child(div().flex_1())
                .child(right),
        )
    }

    /// The main area: the Overview page, or the flow page.
    pub(super) fn story_body(
        &mut self,
        window: &mut Window,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (Some(model), Some(state)) = (self.story.model.clone(), self.story_state()) else {
            return div().into_any_element();
        };
        let (page, accent) = (state.page, colors.accent);
        let focus = self.story.focus.clone();

        let (role, label, inner) = match page {
            Page::Overview => (
                Role::Group,
                "Overview",
                self.story_overview(&model, window, colors, cx),
            ),
            Page::Outdated => (
                Role::Group,
                "Outdated",
                self.story_outdated(&model, colors, cx),
            ),
            Page::Flow(_) => (
                Role::List,
                "Steps",
                div()
                    .size_full()
                    .child(
                        list(
                            self.story.list.clone(),
                            cx.processor(|this, index: usize, window, cx| {
                                this.story_item(index, window, cx)
                            }),
                        )
                        .size_full(),
                    )
                    .child(Scrollbar::vertical(
                        "story-scrollbar",
                        "Steps",
                        self.story.list.clone(),
                    ))
                    .into_any_element(),
            ),
        };

        accessible(
            div()
                .id("story-body")
                .debug_selector(|| "story-body".to_owned()),
            role,
            label,
        )
        .key_context(REVIEW_STORY_CONTEXT)
        .track_focus(&focus)
        .when(!matches!(page, Page::Flow(_)), |body| {
            body.focus_visible(move |style| focus_ring(style, accent))
        })
        .on_action(cx.listener(|this, _: &ToggleStep, _, cx| this.story_toggle_open(cx)))
        .on_action(cx.listener(|this, _: &CommentOnStep, _, cx| this.story_comment_on_step(cx)))
        .on_action(cx.listener(|this, _: &PreviousLine, _, cx| {
            if !this.story_move_line(-1, cx) {
                cx.propagate();
            }
        }))
        .on_action(cx.listener(|this, _: &NextLine, _, cx| {
            if !this.story_move_line(1, cx) {
                cx.propagate();
            }
        }))
        .on_action(cx.listener(|this, _: &PreviousFlow, _, cx| this.story_step_flow(-1, cx)))
        .on_action(cx.listener(|this, _: &NextFlow, _, cx| this.story_step_flow(1, cx)))
        .relative()
        .overflow_hidden()
        .flex_1()
        .min_h_0()
        .bg(colors.term)
        .child(inner)
        .into_any_element()
    }

    /// One row of the flow page.
    fn story_item(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (Some(model), Some(item), Some(task)) = (
            self.story.model.clone(),
            self.story.items.get(index).copied(),
            self.task(),
        ) else {
            return div().into_any_element();
        };
        let Some(state) = self.story.tasks.get(&task) else {
            return div().into_any_element();
        };
        let Page::Flow(flow) = state.page else {
            return div().into_any_element();
        };
        let (selected, open) = (state.selected, state.open);
        let line_cursor = state.cursor.is_some();
        let colors = cx.theme().colors().clone();
        let ring = self.story.focus.is_focused(window);

        let Some(step) = item.step() else {
            return self.story_header(&model, flow, &colors);
        };

        let (Some(at), Some(data)) = (model.steps.get(step).copied(), model.step(step)) else {
            return div().into_any_element();
        };
        let lanes = model.story.lanes.len().max(1);
        let width = lane_rail_width(lanes);
        let indent = 4. + f32::from(data.depth) * 20.;

        let first = index == 1;
        let last = index + 1 == self.story.items.len();

        let row = if let Item::Step(_) = item {
            let rail = LaneRail::new(lanes, at.lane)
                .previous(model.previous_lane(step))
                .last(model.is_last(step));
            let Some(content) = Self::step_row(
                (&model, step, index),
                (
                    selected == step,
                    selected == step && ring,
                    selected == step && !line_cursor,
                    open == Some(step),
                ),
                (indent, first),
                &colors,
                cx,
            ) else {
                return div().into_any_element();
            };

            rail_row(rail, width, content.ml(width))
        } else {
            let line = (!model.is_last(step)).then_some(at.lane);
            let rail = LaneRail::through(lanes, line);
            let content = self.open_item(item, index, ring, &model, &colors, cx);

            rail_row(
                rail,
                width,
                div()
                    .ml(width)
                    .min_w_0()
                    .pl(px(indent + NUMBER_INDENT))
                    .pr(px(16.))
                    .pt(px(item_top(item)))
                    .pb(px(item_bottom(item)))
                    .child(content),
            )
        };

        card_slot(row.into_any_element(), first, last, &colors)
    }

    /// The title, the summary and the lane legend.
    fn story_header(&self, model: &StoryModel, flow: usize, colors: &ThemeColors) -> AnyElement {
        let data = &model.story.flows[flow];

        let chips = model.story.lanes.iter().enumerate().map(|(lane, data)| {
            let color = colors.lane(lane);

            h_flex()
                .id(("story-lane", lane))
                .role(Role::ListItem)
                .aria_label(data.label.clone())
                .h(px(26.))
                .gap(px(7.))
                .px(px(10.))
                .rounded_full()
                .border_1()
                .border_color(colors.line)
                .bg(colors.panel)
                .child(
                    div()
                        .size(px(10.))
                        .flex_none()
                        .rounded_full()
                        .border_2()
                        .border_color(color)
                        .bg(color),
                )
                .child(text(12.).child(data.label.clone()))
        });

        v_flex()
            .px(px(PAGE_PADDING))
            .pt(px(24.))
            .pb(px(16.))
            .gap(px(16.))
            .child(
                v_flex()
                    .gap(px(10.))
                    .child(
                        text(24.)
                            .id("story-flow-title")
                            .role(Role::Heading)
                            .aria_level(1)
                            .aria_label(data.title.clone())
                            .line_height(gpui::relative(1.25))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(data.title.clone()),
                    )
                    .children(self.story.parsed.summaries.get(flow).map(|summary| {
                        div()
                            .max_w(px(TEXT_WIDTH))
                            .child(markdown::render(summary, false, colors))
                    })),
            )
            .child(
                h_flex()
                    .id("story-lanes")
                    .role(Role::List)
                    .aria_label("Lanes")
                    .flex_wrap()
                    .gap(px(6.))
                    .children(chips),
            )
            .into_any_element()
    }

    /// The row of a step: its number, title and symbols, its pill and its check.
    #[expect(
        clippy::too_many_lines,
        reason = "one flat element tree reads best in one place"
    )]
    fn step_row(
        (model, step, index): (&StoryModel, usize, usize),
        (selected, ring, described, open): (bool, bool, bool, bool),
        (indent, first): (f32, bool),
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        let (data, at, code) = (
            model.step(step)?,
            model.steps.get(step).copied()?,
            model.code(step)?,
        );
        let reviewed = model.is_reviewed(step);
        let changed = code.changed;
        let number = at.step + 1;
        let view = cx.entity();
        let (select, toggle, mark) = (view.clone(), view.clone(), view);
        let (accent, line) = (colors.accent, colors.line);

        let (pill, pill_color, pill_bg) = if changed {
            ("changed", colors.ok, colors.ok_bg)
        } else {
            ("unchanged", colors.muted, colors.soft)
        };

        let title = accessible(
            div().id(("story-title-button", step)),
            Role::Button,
            data.title.clone(),
        )
        .debug_selector(move || format!("story-title-{step}"))
        .aria_expanded(open)
        .focusable()
        .tab_stop(true)
        .cursor_pointer()
        .self_start()
        .text_size(px(14.))
        .line_height(gpui::relative(1.4))
        .font_weight(if open {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::MEDIUM
        })
        .text_color(if reviewed { colors.muted } else { colors.fg })
        .focus_visible(move |style| focus_ring(style, accent))
        .on_click(move |_, window, cx| {
            let focus = toggle.read(cx).story.focus.clone();

            window.focus(&focus, cx);
            toggle.update(cx, |this, cx| this.story_toggle_step(step, cx));
        })
        .child(data.title.clone());

        let symbols = h_flex()
            .flex_wrap()
            .gap_x(px(14.))
            .gap_y(px(4.))
            .font_family(MONO_FONT)
            .text_size(px(11.5))
            .text_color(colors.muted)
            .children(
                data.symbols
                    .iter()
                    .cloned()
                    .map(|symbol| div().child(symbol)),
            );

        Some(
            div()
                .id(("story-step", index))
                .debug_selector(move || format!("story-step-{step}"))
                .role(Role::ListItem)
                .aria_label(model.step_label(step, open))
                .aria_selected(selected)
                .when(
                    described,
                    StatefulInteractiveElement::aria_active_descendant,
                )
                .flex()
                .items_start()
                .gap(px(12.))
                .min_w_0()
                .pl(px(indent))
                .pr(px(16.))
                .py(px(12.))
                .when(!first, |row| row.border_t_1().border_color(line))
                .when(selected, |row| row.bg(colors.soft))
                .when(ring, |row| cursor_ring(row, colors))
                .on_click(move |_, window, cx| {
                    let focus = select.read(cx).story.focus.clone();

                    window.focus(&focus, cx);
                    select.update(cx, |this, cx| this.story_select(step, cx));
                })
                .child(
                    mono(12.)
                        .w(px(18.))
                        .flex_none()
                        .pt(px(2.))
                        .text_color(colors.faint)
                        .child(number.to_string()),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap(px(5.))
                        .child(title)
                        .child(symbols),
                )
                .children(
                    model
                        .finding_count(step)
                        .map(|findings| Tag::new(findings).tone(TagTone::Warn)),
                )
                .children(model.is_stale(step).then(|| {
                    div()
                        .id(("story-stale-tag", step))
                        .debug_selector(move || format!("story-stale-tag-{step}"))
                        .child(Tag::new("Out of date").tone(TagTone::Warn))
                }))
                .child(
                    text(11.)
                        .flex_none()
                        .px(px(8.))
                        .py(px(1.))
                        .rounded_full()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(pill_color)
                        .bg(pill_bg)
                        .child(pill),
                )
                .child(
                    div()
                        .flex_none()
                        .mt(px(1.))
                        .debug_selector(move || format!("story-check-{step}"))
                        .child(
                            Checkbox::new(
                                ("story-reviewed", step),
                                format!("Reviewed, step {number}"),
                            )
                            .show_label(false)
                            .toggle_state(reviewed)
                            .on_toggle(move |checked, _, cx| {
                                mark.update(cx, |this, cx| {
                                    this.story_set_reviewed(step, checked, cx);
                                });
                            }),
                        ),
                ),
        )
    }
}

/// A row on the rail: the rail on the left, whatever `content` is beside it.
fn rail_row(rail: LaneRail, width: Pixels, content: impl IntoElement) -> Div {
    div()
        .relative()
        .w_full()
        .child(
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .left_0()
                .w(width)
                .child(rail),
        )
        .child(content)
}

/// One row of the card of steps: its sides, and its rounded ends on the first and last row.
fn card_slot(row: AnyElement, first: bool, last: bool, colors: &ThemeColors) -> AnyElement {
    let card = div()
        .bg(colors.panel)
        .border_color(colors.line)
        .border_l_1()
        .border_r_1()
        .when(first, |card| {
            card.border_t_1().rounded_t(px(9.)).overflow_hidden()
        })
        .when(last, |card| {
            card.border_b_1().rounded_b(px(9.)).overflow_hidden()
        })
        .child(row);

    div()
        .px(px(PAGE_PADDING))
        .when(last, |slot| slot.pb(px(PAGE_PADDING)))
        .child(card)
        .into_any_element()
}

#[cfg(test)]
impl ReviewView {
    /// The item and the offset in it at the top of the story list.
    pub(crate) fn story_scroll_top(&self) -> gpui::ListOffset {
        self.story.list.logical_scroll_top()
    }

    /// Scrolls the story list to the item at `item`.
    pub(crate) fn story_scroll_to(&self, item: usize) {
        self.story.list.scroll_to(gpui::ListOffset {
            item_ix: item,
            offset_in_item: px(0.),
        });
    }

    /// The row the line cursor stands on, as step, block, hunk and line.
    pub(crate) fn story_cursor(&self) -> Option<(usize, usize, usize, usize)> {
        let at = self.story_state()?.cursor?;

        Some((at.step, at.block, at.hunk, at.line))
    }

    /// The items of the commentable rows of the open step's code.
    pub(crate) fn story_row_items(&self) -> Vec<usize> {
        self.story_code_rows()
            .into_iter()
            .map(|(position, _)| position)
            .collect()
    }

    /// The item of the first row of the open step's code that has this kind.
    pub(crate) fn story_row_of(&self, kind: DiffLineKind) -> Option<usize> {
        let model = self.story.model.as_ref()?;

        self.story_code_rows()
            .into_iter()
            .find_map(|(position, at)| {
                let row = model
                    .code(at.step)?
                    .blocks
                    .get(at.block)?
                    .hunks
                    .get(at.hunk)?
                    .lines
                    .get(at.line)?;

                (row.kind == kind).then_some(position)
            })
    }

    /// The line threads and the step threads that the items hold.
    pub(crate) fn story_thread_items(&self) -> (usize, usize) {
        let count =
            |wanted: fn(&Item) -> bool| self.story.items.iter().filter(|i| wanted(i)).count();

        (
            count(|item| matches!(item, Item::Thread { .. })),
            count(|item| matches!(item, Item::StepThread { .. })),
        )
    }

    /// The findings that are neither raised nor dismissed, in story order.
    pub(crate) fn story_to_decide(&self) -> Vec<usize> {
        self.story
            .model
            .as_ref()
            .map_or_else(Vec::new, |model| model.to_decide())
    }

    /// The story finding that is open on Overview.
    pub(crate) fn story_open_finding(&self) -> Option<usize> {
        self.story_state()?.open_finding
    }

    pub(crate) fn story_has_box_row(&self) -> bool {
        self.story
            .items
            .iter()
            .any(|item| matches!(item, Item::Composer(_) | Item::StepComposer(_)))
    }

    pub(crate) fn story_has_fold(&self) -> bool {
        self.story
            .items
            .iter()
            .any(|item| matches!(item, Item::Folded { .. }))
    }

    pub(crate) fn story_scroll_to_fold(&self) {
        let position = self
            .story
            .items
            .iter()
            .position(|item| matches!(item, Item::Folded { .. }));

        if let Some(position) = position {
            self.story.list.scroll_to_reveal_item(position);
        }
    }

    /// The role and label of the banner; `None` while it is hidden.
    pub(crate) fn story_banner_node(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<(Option<Role>, Option<String>)> {
        use gpui::Element as _;

        let input = self.input.clone()?;
        let colors = cx.theme().colors().clone();
        let banner = self.story_banner(&input, &colors)?;
        let mut node = gpui::accesskit::Node::new(Role::Unknown);

        banner.write_a11y_info(&mut node);

        Some((banner.a11y_role(), node.label().map(str::to_owned)))
    }

    /// Whether the dot of a flow is hidden from assistive technology.
    pub(crate) fn story_dot_of_flow_hidden(flow: usize, cx: &mut Context<Self>) -> bool {
        use gpui::Element as _;

        let colors = cx.theme().colors().clone();
        let dot = stale_dot(flow, &colors);
        let mut node = gpui::accesskit::Node::new(Role::Unknown);

        dot.write_a11y_info(&mut node);

        node.is_hidden()
    }

    /// The role and label of the Not in story row of the left column.
    pub(crate) fn story_stale_row_node(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<(Option<Role>, Option<String>)> {
        use gpui::Element as _;

        let model = self.story.model.clone()?;
        let colors = cx.theme().colors().clone();
        let row = Self::not_in_story_row(&model, &colors, cx)?;
        let mut node = gpui::accesskit::Node::new(Role::Unknown);

        row.write_a11y_info(&mut node);

        Some((row.a11y_role(), node.label().map(str::to_owned)))
    }

    /// The role, label and selected state of the row of a step.
    pub(crate) fn story_step_node(
        &mut self,
        step: usize,
        cx: &mut Context<Self>,
    ) -> (Option<Role>, Option<String>, Option<bool>) {
        use gpui::Element as _;

        let Some(model) = self.story.model.clone() else {
            return (None, None, None);
        };
        let colors = cx.theme().colors().clone();
        let selected = self
            .story_state()
            .is_some_and(|state| state.selected == step);
        let Some(row) = Self::step_row(
            (&model, step, step + 1),
            (selected, false, false, false),
            (4., false),
            &colors,
            cx,
        ) else {
            return (None, None, None);
        };
        let mut node = gpui::accesskit::Node::new(Role::Unknown);

        row.write_a11y_info(&mut node);

        (
            row.a11y_role(),
            node.label().map(str::to_owned),
            node.is_selected(),
        )
    }
}
