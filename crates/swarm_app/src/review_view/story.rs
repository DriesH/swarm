//! The Story mode of Review: the left column, the Overview page, and the flow page with its
//! steps on the lane rail.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gpui::{
    AnyElement, ClickEvent, Context, Div, FocusHandle, FontWeight, ListState, Pixels, Role,
    SharedString, Stateful, Window, div, list, px,
};
use swarm_protocol::{DiffLineKind, FileChange, ReviewSource, StoryMark};
use swarm_ui::fonts::MONO_FONT;
use swarm_ui::prelude::*;
use swarm_ui::roving::RovingGrid;
use swarm_ui::styles::focus_ring;
use swarm_ui::{LaneRail, Scrollbar, ThemeColors, lane_rail_width};

use super::{NAV_WIDTH, ReviewInput, ReviewView, cursor_ring, progress_meter, update_workspace};
use crate::actions::{NextFlow, PreviousFlow, REVIEW_STORY_CONTEXT, ToggleStep};
use crate::markdown::{self, Markdown};
use crate::model::TaskId;
use crate::story_model::StoryModel;
use swarm_ui::a11y::accessible;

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
}

/// Where the user stands in the story of one task.
struct TaskStory {
    mode: Mode,
    page: Page,
    /// An index into the steps of the story.
    selected: usize,
    /// At most one step is open.
    open: Option<usize>,
    /// The folded blocks the user opened with Show, as (step, block).
    shown: HashSet<(usize, usize)>,
    /// The story these belong to. Another story clears `shown`.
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
            | Self::Actions(step)
            | Self::BlockHeader { step, .. }
            | Self::Hunk { step, .. }
            | Self::Line { step, .. }
            | Self::Note { step, .. }
            | Self::Folded { step, .. }
            | Self::Test { step, .. } => Some(step),
        }
    }
}

/// The parsed Markdown of a story, by place, so it is parsed once per posted story.
#[derive(Default)]
struct Parsed {
    json: String,
    overview: Option<Rc<Markdown>>,
    summaries: Vec<Rc<Markdown>>,
    whats: Vec<Rc<Markdown>>,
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
        }
    }

    /// Takes what the workspace shows now. A new story is parsed again, and the steps list
    /// keeps its place. A new check only works out the reviewed steps again.
    pub(super) fn sync(&mut self, input: &ReviewInput) {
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
                    page: Page::Overview,
                    selected: 0,
                    open: None,
                    shown: HashSet::new(),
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
            state.shown.clear();
            state.seen.clone_from(&input.story);
        }

        if marks_changed || fresh || new_story {
            if story_changed || fresh {
                clamp(state, &model);
            }

            let items = build_items(&model, state);
            self.set_items(items, fresh || task_changed || self.items.is_empty());
        }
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

        self.list
            .splice(before..old.len() - after, items.len() - before - after);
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

/// The items of the page: nothing on Overview, else the header, the steps and the content
/// of the open step.
fn build_items(model: &StoryModel, state: &TaskStory) -> Vec<Item> {
    let Page::Flow(flow) = state.page else {
        return Vec::new();
    };
    let mut items = vec![Item::Header];

    for step in model.flow_steps(flow) {
        items.push(Item::Step(step));

        if state.open == Some(step) {
            open_items(model, state, step, &mut items);
        }
    }

    items
}

fn open_items(model: &StoryModel, state: &TaskStory, step: usize, items: &mut Vec<Item>) {
    let Some(data) = model.step(step) else {
        return;
    };

    if !data.what.trim().is_empty() {
        items.push(Item::What(step));
    }

    let Some(code) = model.code(step) else {
        return;
    };
    if !code.blocks.is_empty() {
        items.push(Item::CodeCaption(step));
    }

    for (block, data) in code.blocks.iter().enumerate() {
        let other = model.reviewed_elsewhere(step, block);

        if let Some(other) = other
            && !state.shown.contains(&(step, block))
        {
            items.push(Item::Folded { step, block, other });
            continue;
        }

        items.push(Item::BlockHeader { step, block });
        block_items(step, block, data, items);
        items.push(Item::BlockEnd(step));
    }

    if !data.tests.is_empty() {
        items.push(Item::TestsCaption(step));
        items.extend((0..data.tests.len()).map(|test| Item::Test { step, test }));
    }

    items.push(Item::Actions(step));
}

fn block_items(
    step: usize,
    block: usize,
    data: &swarm_protocol::StoryBlock,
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

    for (hunk, data) in data.hunks.iter().enumerate() {
        if hunk > 0 {
            items.push(Item::Hunk { step, block, hunk });
        }

        let (mut old, mut new) = (data.old_start, data.new_start);

        for (line, row) in data.lines.iter().enumerate() {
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
        }
    }

    if data.truncated {
        items.push(note(BlockNote::Cut));
    }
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
        let Some(state) = self.story.tasks.get_mut(&task) else {
            return;
        };

        edit(state, &model);
        let items = build_items(&model, state);

        self.story.set_items(items, reset);
        cx.notify();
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
                    .child(overview),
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
            .children(Self::other_nav_row(&model, colors, cx))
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
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.story_open_page(page, cx);
                window.focus(&this.story.focus, cx);
            }))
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
        .when(page == Page::Overview, |body| {
            body.focus_visible(move |style| focus_ring(style, accent))
        })
        .on_action(cx.listener(|this, _: &ToggleStep, _, cx| this.story_toggle_open(cx)))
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
            let content = self.open_item(item, index, &model, &colors, cx);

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
        (selected, ring, open): (bool, bool, bool),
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
                .when(selected, StatefulInteractiveElement::aria_active_descendant)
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
            (selected, false, false),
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
