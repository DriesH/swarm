//! The Overview page of the Story mode: the title and facts, the flow map, the side panel,
//! and the Other changes row of the left column.

use gpui::{
    AnyElement, ClickEvent, Context, Div, FontWeight, KeyDownEvent, Role, SharedString, Stateful,
    Window, div, linear_color_stop, linear_gradient, px, relative,
};
use swarm_ui::a11y::accessible;
use swarm_ui::prelude::*;
use swarm_ui::styles::focus_ring;
use swarm_ui::{ThemeColors, Tooltip};

use super::{PAGE_PADDING, Page, TEXT_WIDTH, caption, mono, plural_of, text};
use crate::markdown;
use crate::review_view::ReviewView;
use crate::story_model::StoryModel;

/// Width of the side panel.
const ASIDE_WIDTH: f32 = 320.;
/// Space between the main column and the side panel.
const COLUMN_GAP: f32 = 28.;
/// The least width of the Flow title column of the map.
const TITLE_MIN_WIDTH: f32 = 160.;
/// The width the Flow title column of the map starts from, before it grows or shrinks.
const TITLE_BASIS_WIDTH: f32 = 220.;
/// The least width of a lane column of the map.
const LANE_MIN_WIDTH: f32 = 96.;
/// The padding on each side of a lane cell of the map.
const CELL_PADDING: f32 = 6.;
/// Width of the Reviewed column of the map.
const REVIEWED_WIDTH: f32 = 96.;
/// The width of the fade at an edge of the map that hides content.
const FADE_WIDTH: f32 = 28.;
/// The side of a dot's target.
const DOT_TARGET: f32 = 24.;
/// The rows of the To decide list before Show more.
const DECIDE_ROWS: usize = 5;

/// A card of rows with a border and rounded corners.
fn card(id: &'static str, colors: &ThemeColors) -> Stateful<Div> {
    v_flex()
        .id(id)
        .rounded(px(10.))
        .border_1()
        .border_color(colors.line)
        .bg(colors.panel)
        .overflow_hidden()
}

/// The widths of the lane columns of the map: room for the most dots the lane has in one
/// flow, and at least `LANE_MIN_WIDTH`.
fn lane_widths(model: &StoryModel) -> Vec<f32> {
    let lanes = model.story.lanes.len().max(1);
    let mut most = vec![0_usize; lanes];

    for flow in 0..model.flows.len() {
        let mut counts = vec![0_usize; lanes];

        for step in model.map_order(flow) {
            if let Some(count) = model.steps.get(step).and_then(|at| counts.get_mut(at.lane)) {
                *count += 1;
            }
        }

        for (most, count) in most.iter_mut().zip(counts) {
            *most = (*most).max(count);
        }
    }

    most.into_iter()
        .map(|dots| {
            let dots = f32::from(u16::try_from(dots).unwrap_or(u16::MAX));

            (dots * DOT_TARGET + 2. * CELL_PADDING).max(LANE_MIN_WIDTH)
        })
        .collect()
}

/// A decorative fade from the panel color over an edge of the map that hides content.
fn fade(selector: &'static str, right: bool, colors: &ThemeColors) -> Div {
    let (from, to) = if right {
        (colors.panel.opacity(0.), colors.panel)
    } else {
        (colors.panel, colors.panel.opacity(0.))
    };
    let edge = div().absolute().top_0().bottom_0().w(px(FADE_WIDTH));
    let edge = if right { edge.right_0() } else { edge.left_0() };

    edge.debug_selector(move || selector.to_owned())
        .bg(linear_gradient(
            90.,
            linear_color_stop(from, 0.),
            linear_color_stop(to, 1.),
        ))
}

/// A cell of the flow map: it centers what it holds.
fn cell(id: (&'static str, usize), role: Role) -> Stateful<Div> {
    div().id(id).role(role).flex().items_center().min_w_0()
}

impl ReviewView {
    /// The Overview page: the story on the left, with the flow map, and the side panel.
    pub(super) fn story_overview(
        &mut self,
        model: &StoryModel,
        window: &mut Window,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let sizes: Vec<usize> = model.flows.iter().map(|range| range.len).collect();

        self.story.grid.sync(&sizes, cx);
        self.story.grid.follow_focus(window);
        self.reveal_focused_dot(model, window);
        self.reveal_focused_title(model, window, cx);

        let facts = format!(
            "{} \u{b7} {} \u{b7} {} \u{b7} {}",
            model.short_commit(),
            plural_of(model.flows.len(), "flow", "flows"),
            plural_of(model.steps.len(), "step", "steps"),
            plural_of(model.file_count(), "file", "files"),
        );

        let main = v_flex()
            .flex_1()
            .min_w_0()
            .gap(px(16.))
            .child(
                text(24.)
                    .id("story-title")
                    .debug_selector(|| "story-title".to_owned())
                    .role(Role::Heading)
                    .aria_level(1)
                    .aria_label(model.story.title.clone())
                    .line_height(relative(1.25))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(model.story.title.clone()),
            )
            .child(mono(11.).text_color(colors.faint).child(facts))
            .children(self.story.parsed.overview.as_ref().map(|overview| {
                div()
                    .max_w(px(TEXT_WIDTH))
                    .child(markdown::render(overview, false, colors))
            }))
            .child(self.story_comments(colors, cx))
            .child(
                caption(
                    ("story-caption", 0),
                    format!("Flows \u{b7} {}", model.flows.len()),
                    colors,
                )
                .mt(px(8.)),
            )
            .child(self.flow_map(model, colors, cx));

        div()
            .id("story-overview")
            .size_full()
            .overflow_y_scroll()
            .restrict_scroll_to_axis()
            .px(px(PAGE_PADDING))
            .py(px(24.))
            .child(
                h_flex()
                    .items_start()
                    .gap(px(COLUMN_GAP))
                    .child(main)
                    .child(self.story_aside(model, colors, cx)),
            )
            .into_any_element()
    }

    /// The Comment button of the story, its comments and the comment box.
    fn story_comments(&mut self, colors: &ThemeColors, cx: &mut Context<Self>) -> AnyElement {
        let notes = self.story_notes();
        let threads = notes.on_step(None);
        let boxed = notes.box_on_step(None);
        let view = cx.entity();

        let button = h_flex().child(
            Button::new("story-comment-story", "Comment")
                .variant(ButtonVariant::Secondary)
                .debug_selector(|| "story-comment-story".to_owned())
                .on_click(move |_, _, cx| {
                    view.update(cx, ReviewView::story_comment_on_story);
                }),
        );

        let name = SharedString::default();
        let cards: Vec<AnyElement> = threads
            .into_iter()
            .enumerate()
            .map(|(index, comment)| self.thread_card(comment, (&name, false), index, colors, cx))
            .collect();
        let composer = boxed.then(|| self.composer_card(false, colors, cx));
        let any = !cards.is_empty() || composer.is_some();

        v_flex()
            .gap(px(10.))
            .child(button)
            .when(any, |column| {
                column.child(caption(("story-caption", 3), "Comments", colors))
            })
            .children(
                cards
                    .into_iter()
                    .chain(composer)
                    .map(|card| div().max_w(px(TEXT_WIDTH)).child(card)),
            )
            .into_any_element()
    }

    /// The Outdated page: the comments on steps that left the story.
    pub(super) fn story_outdated(
        &mut self,
        _model: &StoryModel,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let name = SharedString::default();
        let notes = self.story_notes();
        let rows: Vec<AnyElement> = notes
            .outdated()
            .into_iter()
            .enumerate()
            .map(|(index, comment)| {
                let title = self
                    .input
                    .as_ref()
                    .and_then(|input| input.comments.get(comment))
                    .and_then(|comment| comment.anchor.step())
                    .map(|anchor| anchor.title.clone())
                    .unwrap_or_default();
                let card = self.thread_card(comment, (&name, false), index, colors, cx);

                v_flex()
                    .gap(px(6.))
                    .max_w(px(TEXT_WIDTH))
                    .child(
                        text(12.)
                            .id(("story-outdated-step", index))
                            .role(Role::Label)
                            .aria_label(format!("Step {title}"))
                            .text_color(colors.muted)
                            .child(title),
                    )
                    .child(card)
                    .into_any_element()
            })
            .collect();

        div()
            .id("story-outdated")
            .size_full()
            .overflow_y_scroll()
            .px(px(PAGE_PADDING))
            .py(px(24.))
            .child(
                v_flex()
                    .gap(px(20.))
                    .child(
                        text(24.)
                            .id("story-outdated-title")
                            .debug_selector(|| "story-outdated-title".to_owned())
                            .role(Role::Heading)
                            .aria_level(1)
                            .aria_label("Outdated")
                            .line_height(relative(1.25))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Outdated"),
                    )
                    .children(rows),
            )
            .into_any_element()
    }

    /// The Outdated row of the left column. `None` without outdated comments.
    pub(super) fn outdated_nav_row(
        &self,
        current: bool,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let total = self.story_notes().outdated().len();
        if total == 0 {
            return None;
        }

        let label = format!("Outdated, {}", plural_of(total, "comment", "comments"));
        let row = Self::story_nav_row(
            "story-outdated-row",
            label,
            current,
            Page::Outdated,
            colors,
            cx,
        )
        .h(px(30.))
        .items_center()
        .child(
            text(13.)
                .flex_1()
                .text_color(colors.muted)
                .child("Outdated"),
        )
        .child(mono(11.).text_color(colors.faint).child(total.to_string()));

        Some(div().px(px(8.)).child(row).into_any_element())
    }

    /// Scrolls the map sideways so the focused dot shows, once per focus.
    fn reveal_focused_dot(&mut self, model: &StoryModel, window: &Window) {
        let (row, col) = self.story.grid.active();
        let focused = model.map_order(row).get(col).is_some()
            && self.story.grid.handle(row, col).is_focused(window);

        if !focused {
            self.story.revealed = None;
            return;
        }

        let viewport = self.story.map_scroll.bounds().size.width;
        if self.story.revealed == Some((row, col)) || viewport <= px(0.) {
            return;
        }

        let order = model.map_order(row);
        let lane_of = |step: &usize| model.steps.get(*step).map(|at| at.lane);
        let lane = order.get(col).and_then(lane_of);
        let Some(lane) = lane else {
            return;
        };

        let before = order
            .iter()
            .take(col)
            .filter(|step| lane_of(step) == Some(lane))
            .count();
        let lanes_before: f32 = lane_widths(model).iter().take(lane).sum();
        let dots = f32::from(u16::try_from(before).unwrap_or(u16::MAX));
        let left = px(TITLE_MIN_WIDTH + lanes_before + CELL_PADDING + dots * DOT_TARGET);
        let right = left + px(DOT_TARGET);

        let mut offset = self.story.map_scroll.offset();
        if left + offset.x < px(0.) {
            offset.x = -left;
        } else if right + offset.x > viewport {
            offset.x = viewport - right;
        }

        self.story.map_scroll.set_offset(offset);
        self.story.revealed = Some((row, col));
    }

    /// Which edges of the flow map hide content: the left and the right one.
    fn story_map_fades(&self) -> (bool, bool) {
        let offset = self.story.map_scroll.offset().x;
        let max = self.story.map_scroll.max_offset().x;

        (offset < px(-0.5), -offset < max - px(0.5))
    }

    /// Scrolls the map back to its left edge when a flow title takes focus, once per focus.
    fn reveal_focused_title(
        &mut self,
        model: &StoryModel,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        while self.story.titles.len() < model.flows.len() {
            self.story.titles.push(cx.focus_handle().tab_stop(true));
        }

        let focused = self
            .story
            .titles
            .iter()
            .take(model.flows.len())
            .position(|handle| handle.is_focused(window));

        if focused.is_some() && focused != self.story.title_revealed {
            let mut offset = self.story.map_scroll.offset();

            offset.x = px(0.);
            self.story.map_scroll.set_offset(offset);
        }

        self.story.title_revealed = focused;
    }

    /// The flows by lane: one row per flow, one column per lane, a dot per step.
    fn flow_map(
        &self,
        model: &StoryModel,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let lanes = model.story.lanes.len().max(1);

        let head = |label: &'static str, id: usize, right: bool| {
            let cell = cell(("story-map-head", id), Role::ColumnHeader)
                .px(px(16.))
                .py(px(10.))
                .child(text(12.).font_weight(FontWeight::MEDIUM).child(label));

            if right {
                cell.w(px(REVIEWED_WIDTH)).flex_none().justify_end()
            } else {
                cell.flex_basis(px(TITLE_BASIS_WIDTH))
                    .min_w(px(TITLE_MIN_WIDTH))
                    .flex_grow_1()
            }
        };
        let widths = lane_widths(model);
        let min_width = TITLE_MIN_WIDTH + REVIEWED_WIDTH + widths.iter().sum::<f32>();

        let lane_heads = widths.iter().enumerate().map(|(lane, width)| {
            let label: SharedString = model
                .story
                .lanes
                .get(lane)
                .map(|data| data.label.clone())
                .unwrap_or_default()
                .into();
            let tooltip = label.clone();

            cell(("story-map-lane", lane), Role::ColumnHeader)
                .debug_selector(move || format!("story-map-lane-{lane}"))
                .aria_label(label.clone())
                .tooltip(move |_, cx| Tooltip::text(tooltip.clone(), cx))
                .flex_basis(px(*width))
                .min_w(px(*width))
                .flex_grow_1()
                .flex_shrink_0()
                .px(px(10.))
                .py(px(10.))
                .child(
                    h_flex()
                        .w_full()
                        .gap(px(6.))
                        .child(
                            div()
                                .size(px(8.))
                                .flex_none()
                                .rounded_full()
                                .bg(colors.lane(lane)),
                        )
                        .child(
                            text(12.)
                                .debug_selector(move || format!("story-map-lane-label-{lane}"))
                                .flex_1()
                                .min_w_0()
                                .line_clamp(2)
                                .text_ellipsis()
                                .font_weight(FontWeight::MEDIUM)
                                .child(label),
                        ),
                )
        });

        let header = h_flex()
            .id("story-map-head")
            .role(Role::Row)
            .text_color(colors.muted)
            .child(head("Flow", 0, false))
            .children(lane_heads)
            .child(head("Reviewed", 1, true));

        let key_view = cx.entity();
        let rows: Vec<_> = (0..model.flows.len())
            .map(|flow| self.map_row(model, flow, &widths, colors, cx))
            .collect();

        // The scroll range is known after the first paint: show the fades then.
        if self.story.map_scroll.bounds().size.width <= px(0.) {
            cx.notify();
        }
        let (left_fade, right_fade) = self.story_map_fades();

        let table = v_flex()
            .flex_none()
            .w_full()
            .min_w(px(min_width))
            .child(header)
            .children(rows);

        card("story-flow-map", colors)
            .debug_selector(|| "story-flow-map".to_owned())
            .role(Role::Table)
            .aria_label("Flows by lane")
            .aria_row_count(model.flows.len() + 1)
            .aria_column_count(lanes + 2)
            .on_key_down(move |event: &KeyDownEvent, window, cx| {
                let handled = key_view.update(cx, |this, cx| {
                    this.story_dot_focused(window)
                        && this.story.grid.handle_key(&event.keystroke, window, cx)
                });

                if handled {
                    cx.stop_propagation();
                }
            })
            .child(
                div()
                    .relative()
                    .child(
                        div()
                            .id("story-flow-map-scroll")
                            .overflow_x_scroll()
                            .restrict_scroll_to_axis()
                            .track_scroll(&self.story.map_scroll)
                            .child(table),
                    )
                    .children(left_fade.then(|| fade("story-flow-map-fade-left", false, colors)))
                    .children(right_fade.then(|| fade("story-flow-map-fade-right", true, colors))),
            )
    }

    fn map_row(
        &self,
        model: &StoryModel,
        flow: usize,
        widths: &[f32],
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let lanes = widths.len();
        let (done, size) = model.flow_progress(flow);
        let order = model.map_order(flow);
        let accent = colors.accent;

        let flow_title = model
            .story
            .flows
            .get(flow)
            .map_or("", |data| data.title.as_str())
            .to_owned();

        let title_focus = self
            .story
            .titles
            .get(flow)
            .cloned()
            .unwrap_or_else(|| cx.focus_handle().tab_stop(true));

        let title = accessible(
            div().id(("story-map-flow", flow)),
            Role::Button,
            model.flow_label(flow),
        )
        .debug_selector(move || format!("story-map-flow-{flow}"))
        .track_focus(&title_focus)
        .cursor_pointer()
        .min_w_0()
        .rounded(px(4.))
        .focus_visible(move |style| focus_ring(style, accent))
        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
            this.story_open_page(Page::Flow(flow), cx);
            window.focus(&this.story.focus, cx);
        }))
        .child(text(13.5).font_weight(FontWeight::MEDIUM).child(flow_title));

        let cells = widths.iter().enumerate().map(|(lane, width)| {
            let dots = order
                .iter()
                .enumerate()
                .filter(|(_, step)| model.steps.get(**step).is_some_and(|at| at.lane == lane))
                .filter_map(|(col, step)| self.story_dot(model, (flow, col), *step, colors, cx))
                .collect::<Vec<_>>();

            cell(("story-map-cell", flow * lanes + lane), Role::Cell)
                .flex_basis(px(*width))
                .min_w(px(*width))
                .flex_grow_1()
                .flex_shrink_0()
                .px(px(CELL_PADDING))
                .py(px(8.))
                .child(h_flex().children(dots))
        });

        let reviewed_color = if size > 0 && done == size {
            colors.ok
        } else {
            colors.faint
        };

        h_flex()
            .id(("story-map-row", flow))
            .role(Role::Row)
            .border_t_1()
            .border_color(colors.line)
            .child(
                cell(("story-map-title", flow), Role::RowHeader)
                    .flex_basis(px(TITLE_BASIS_WIDTH))
                    .min_w(px(TITLE_MIN_WIDTH))
                    .flex_grow_1()
                    .px(px(16.))
                    .py(px(12.))
                    .child(title),
            )
            .children(cells)
            .child(
                cell(("story-map-reviewed", flow), Role::Cell)
                    .w(px(REVIEWED_WIDTH))
                    .flex_none()
                    .justify_end()
                    .px(px(16.))
                    .py(px(12.))
                    .child(
                        mono(11.)
                            .text_color(reviewed_color)
                            .child(format!("{done}/{size}")),
                    ),
            )
    }

    /// The dot of a step: a ring in its lane's color, filled when the step is reviewed.
    fn story_dot(
        &self,
        model: &StoryModel,
        (row, col): (usize, usize),
        step: usize,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        let color = colors.lane(model.steps.get(step)?.lane);
        let reviewed = model.is_reviewed(step);
        let (soft, accent) = (colors.soft, colors.accent);
        let tooltip = model.dot_tooltip(step);
        let handle = self.story.grid.handle(row, col).clone();

        let dot = accessible(
            div().id(("story-dot", step)),
            Role::Button,
            model.dot_label(step),
        )
        .debug_selector(move || format!("story-dot-{step}"))
        .track_focus(&handle)
        .cursor_pointer()
        .size(px(DOT_TARGET))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(6.))
        .hover(move |style| style.bg(soft))
        .focus_visible(move |style| focus_ring(style, accent))
        .tooltip(move |_, cx| Tooltip::text(tooltip.clone(), cx))
        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
            this.story.grid.set_active(row, col);
            this.story_show_step(step, window, cx);
        }))
        .child(
            div()
                .size(px(10.))
                .rounded_full()
                .border_2()
                .border_color(color)
                .when(reviewed, |circle| circle.bg(color)),
        );

        Some(dot)
    }

    /// A dot of the flow map has the keyboard focus.
    fn story_dot_focused(&self, window: &Window) -> bool {
        let (row, col) = self.story.grid.active();
        let exists = self
            .story
            .model
            .as_ref()
            .is_some_and(|model| model.flows.get(row).is_some_and(|range| col < range.len));

        exists && self.story.grid.handle(row, col).is_focused(window)
    }

    /// The side panel: the findings to decide, the other changes and the facts of the story.
    fn story_aside(
        &self,
        model: &StoryModel,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let decide = self.to_decide_section(model, colors, cx);
        let others = &model.story.other;

        let other = (!others.is_empty()).then(|| {
            let rows = others.iter().enumerate().map(|(index, change)| {
                Self::other_row(index, &change.path, &change.reason, colors, cx)
            });

            v_flex()
                .gap(px(12.))
                .child(caption(
                    ("story-caption", 1),
                    format!(
                        "Other changes \u{b7} {}",
                        plural_of(others.len(), "file", "files")
                    ),
                    colors,
                ))
                .child(card("story-other", colors).children(rows))
        });

        let facts = [
            ("Commit", model.short_commit().to_owned()),
            ("Flows", model.flows.len().to_string()),
            ("Steps", model.steps.len().to_string()),
            ("Files", model.file_count().to_string()),
        ];
        let fact_rows = facts
            .into_iter()
            .enumerate()
            .map(|(index, (label, value))| {
                h_flex()
                    .id(("story-fact", index))
                    .role(Role::Label)
                    .aria_label(label)
                    .aria_value(value.clone())
                    .h(px(30.))
                    .px(px(14.))
                    .when(index > 0, |row| row.border_t_1().border_color(colors.line))
                    .child(text(12.5).flex_1().text_color(colors.muted).child(label))
                    .child(mono(11.5).child(value))
            });

        v_flex()
            .id("story-details")
            .role(Role::Complementary)
            .aria_label("Story details")
            .w(px(ASIDE_WIDTH))
            .flex_none()
            .gap(px(22.))
            .pt(px(4.))
            .children(decide)
            .children(other)
            .child(
                v_flex()
                    .gap(px(12.))
                    .child(caption(("story-caption", 2), "Story", colors))
                    .child(card("story-facts", colors).children(fact_rows)),
            )
    }

    /// The To decide list: a caption and a card with a row per finding that is not raised
    /// or dismissed. `None` when nothing is left to decide.
    fn to_decide_section(
        &self,
        model: &StoryModel,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let pending = model.to_decide();
        let total = pending.len();
        if total == 0 {
            return None;
        }

        let state = self.story_state()?;
        let open_at = pending
            .iter()
            .position(|finding| state.open_finding == Some(*finding));
        let all = state.all_decide || open_at.is_some_and(|at| at >= DECIDE_ROWS);
        let shown = if all { total } else { total.min(DECIDE_ROWS) };

        let rows: Vec<AnyElement> = pending
            .iter()
            .take(shown)
            .enumerate()
            .map(|(place, finding)| {
                let open = state.open_finding == Some(*finding);

                self.decide_row((place, total), *finding, open, model, colors, cx)
            })
            .collect();

        let more = (shown < total).then(|| {
            let left = total - shown;
            let label = format!("Show {left} more");
            let (soft, accent, line) = (colors.soft, colors.accent, colors.line);

            accessible(div().id("story-decide-more"), Role::Button, label.clone())
                .debug_selector(|| "story-decide-more".to_owned())
                .focusable()
                .tab_stop(true)
                .cursor_pointer()
                .h(px(36.))
                .w_full()
                .flex()
                .items_center()
                .justify_center()
                .border_t_1()
                .border_color(line)
                .hover(move |style| style.bg(soft))
                .focus_visible(move |style| focus_ring(style, accent))
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.story_show_all_decide(cx);
                }))
                .child(
                    text(12.)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(colors.muted)
                        .child(label),
                )
        });

        Some(
            v_flex()
                .gap(px(12.))
                .child(caption(
                    ("story-caption", 4),
                    format!("To decide \u{b7} {total}"),
                    colors,
                ))
                .child(
                    card("story-decide", colors)
                        .child(
                            v_flex()
                                .id("story-decide-list")
                                .role(Role::List)
                                .aria_label("Findings to decide")
                                .children(rows),
                        )
                        .children(more),
                )
                .into_any_element(),
        )
    }

    /// A row of the To decide list. A finding of a step opens its step; a finding of the
    /// story opens in place with Raise it and Not an issue.
    #[expect(
        clippy::too_many_lines,
        reason = "one flat element tree reads best in one place"
    )]
    fn decide_row(
        &self,
        (place, total): (usize, usize),
        finding: usize,
        open: bool,
        model: &StoryModel,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(data) = model.finding(finding) else {
            return div().into_any_element();
        };
        let on_story = model.finding_step(finding).is_none();
        let (soft, accent, line) = (colors.soft, colors.accent, colors.line);
        let mut label = model.decide_label(place, total, finding);
        if on_story && open {
            label.push_str(", open");
        }

        let button = accessible(div().id(("story-decide-row", place)), Role::Button, label)
            .debug_selector(move || format!("story-decide-{place}"))
            .focusable()
            .tab_stop(true)
            .cursor_pointer()
            .flex()
            .items_start()
            .gap(px(10.))
            .px(px(12.))
            .py(px(10.))
            .when(!open, |row| row.hover(move |style| style.bg(soft)))
            .focus_visible(move |style| focus_ring(style, accent))
            .when(on_story, |row| row.aria_expanded(open))
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                if on_story {
                    this.story_toggle_finding_row(finding, cx);
                } else {
                    this.story_show_finding(finding, window, cx);
                }
            }))
            .child(
                div().mt(px(3.)).child(
                    Icon::new(IconName::Flag)
                        .size(IconSize::XSmall)
                        .color(Color::Warn),
                ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(2.))
                    .child(if open {
                        text(13.5)
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(data.title.clone())
                    } else {
                        text(13.5).truncate().child(data.title.clone())
                    })
                    .child(
                        text(12.)
                            .truncate()
                            .text_color(colors.muted)
                            .child(model.finding_place(finding)),
                    ),
            )
            .when(!open, |row| {
                row.child(
                    div().mt(px(3.)).child(
                        Icon::new(IconName::ChevronRight)
                            .size(IconSize::Small)
                            .color(Color::Faint),
                    ),
                )
            });

        let body = self.story.parsed.findings.get(finding).cloned();
        let view = cx.entity();
        let dismiss_view = view.clone();
        let title = data.title.clone();

        let detail = (on_story && open).then(|| {
            v_flex()
                .gap(px(8.))
                .px(px(12.))
                .pb(px(10.))
                .children(
                    body.map(|body| markdown::render_in(&body, false, colors, (13., colors.muted))),
                )
                .child(
                    h_flex()
                        .gap(px(8.))
                        .child(
                            Button::new(("story-decide-raise", place), "Raise it")
                                .variant(ButtonVariant::Primary)
                                .accessible_label(format!("Raise it, {title}"))
                                .debug_selector(|| "story-decide-raise".to_owned())
                                .on_click(move |_, _, cx| {
                                    view.update(cx, |this, cx| {
                                        this.story_raise_finding(finding, cx);
                                    });
                                }),
                        )
                        .child(
                            Button::new(("story-decide-dismiss", place), "Not an issue")
                                .variant(ButtonVariant::Secondary)
                                .accessible_label(format!("Not an issue, {title}"))
                                .debug_selector(|| "story-decide-dismiss".to_owned())
                                .on_click(move |_, _, cx| {
                                    dismiss_view.update(cx, |this, cx| {
                                        this.story_set_dismissed(finding, true, cx);
                                    });
                                }),
                        ),
                )
        });

        div()
            .id(("story-decide-item", place))
            .role(Role::ListItem)
            .relative()
            .when(place > 0, |item| item.border_t_1().border_color(line))
            .when(open, |item| {
                item.bg(colors.raised).child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left_0()
                        .w(px(3.))
                        .bg(colors.warn),
                )
            })
            .child(button)
            .children(detail)
            .into_any_element()
    }

    /// A row of the other changes: it shows the file in Files.
    fn other_row(
        index: usize,
        path: &str,
        reason: &str,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let (soft, accent, line) = (colors.soft, colors.accent, colors.line);
        let target = path.to_owned();

        accessible(
            div().id(("story-other", index)),
            Role::Button,
            format!("{path}, {reason}"),
        )
        .debug_selector(move || format!("story-other-{index}"))
        .focusable()
        .tab_stop(true)
        .cursor_pointer()
        .h(px(38.))
        .flex()
        .items_center()
        .gap(px(10.))
        .px(px(14.))
        .when(index > 0, |row| row.border_t_1().border_color(line))
        .hover(move |style| style.bg(soft))
        .focus_visible(move |style| focus_ring(style, accent))
        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
            this.story_show_file(&target, window, cx);
        }))
        .child(
            Icon::new(IconName::File)
                .size(IconSize::Medium)
                .color(Color::Faint),
        )
        .child(
            mono(12.5)
                .flex_1()
                .min_w_0()
                .truncate()
                .child(SharedString::from(path.to_owned())),
        )
        .child(Tag::new(reason.to_owned()))
    }

    /// The divider and the Other changes row of the left column. `None` without other changes.
    pub(super) fn other_nav_row(
        model: &StoryModel,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let first = model.story.other.first()?.path.clone();
        let files = plural_of(model.story.other.len(), "file", "files");
        let badge = mono(11.).text_color(colors.faint).child(files.clone());
        let row = Self::file_nav_row(
            "story-other-row",
            "Other changes",
            &files,
            first,
            badge.into_any_element(),
            colors,
            cx,
        );

        Some(
            v_flex()
                .px(px(8.))
                .child(div().h(px(1.)).mx(px(8.)).my(px(12.)).bg(colors.line))
                .child(row)
                .into_any_element(),
        )
    }

    /// The Not in story row of the left column, under Other changes. `None` when the story
    /// leaves no file out. It has its own divider when Other changes has none above it.
    pub(super) fn not_in_story_nav_row(
        model: &StoryModel,
        divider: bool,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let row = Self::not_in_story_row(model, colors, cx)?;

        Some(
            v_flex()
                .px(px(8.))
                .when(divider, |column| {
                    column.child(div().h(px(1.)).mx(px(8.)).my(px(12.)).bg(colors.line))
                })
                .child(row)
                .into_any_element(),
        )
    }

    pub(super) fn not_in_story_row(
        model: &StoryModel,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        let first = model.not_in_story_files().first()?.path.clone();
        let files = plural_of(model.not_in_story_files().len(), "file", "files");
        let tag = Tag::new(files.clone()).tone(TagTone::Warn);

        Some(Self::file_nav_row(
            "story-stale-row",
            "Not in story",
            &files,
            first,
            tag.into_any_element(),
            colors,
            cx,
        ))
    }

    /// A row of the left column that shows `first` in Files: a title and a trailing badge.
    fn file_nav_row(
        id: &'static str,
        title: &'static str,
        files: &str,
        first: String,
        badge: AnyElement,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let (soft, accent) = (colors.soft, colors.accent);

        accessible(div().id(id), Role::Button, format!("{title}, {files}"))
            .debug_selector(|| id.to_owned())
            .focusable()
            .tab_stop(true)
            .cursor_pointer()
            .h(px(30.))
            .flex()
            .items_center()
            .gap(px(8.))
            .px(px(8.))
            .rounded(px(7.))
            .hover(move |style| style.bg(soft))
            .focus_visible(move |style| focus_ring(style, accent))
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.story_show_file(&first, window, cx);
            }))
            .child(text(13.).flex_1().text_color(colors.muted).child(title))
            .child(badge)
    }

    /// Opens a step from the flow map: its flow page, with the step selected and open.
    fn story_show_step(&mut self, step: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(at) = self
            .story
            .model
            .as_ref()
            .and_then(|model| model.steps.get(step).copied())
        else {
            return;
        };

        self.story_open_page(Page::Flow(at.flow), cx);
        self.story_update(false, cx, |state, _| {
            state.selected = step;
            state.open = Some(step);
        });
        self.story_reveal_selected();

        window.focus(&self.story.focus, cx);
    }

    /// Shows a file of the story's other changes in Files.
    fn story_show_file(&mut self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.show_in_files(path, cx);

        window.focus(&self.body_focus, cx);
    }
}

#[cfg(test)]
impl ReviewView {
    /// The focus handle of a dot of the flow map.
    pub(crate) fn story_dot_focus(&self, row: usize, col: usize) -> gpui::FocusHandle {
        self.story.grid.handle(row, col).clone()
    }

    /// The focus of the title of a flow of the map.
    pub(crate) fn story_title_focus(&self, flow: usize) -> gpui::FocusHandle {
        self.story.titles[flow].clone()
    }

    /// How far the flow map can scroll sideways.
    pub(crate) fn story_map_max_offset(&self) -> gpui::Pixels {
        self.story.map_scroll.max_offset().x
    }

    /// How far the flow map is scrolled sideways, as a number of at most zero.
    pub(crate) fn story_map_offset(&self) -> gpui::Pixels {
        self.story.map_scroll.offset().x
    }

    /// The column of the last dot of a row of the flow map.
    pub(crate) fn story_map_last_dot_of_row(&self, row: usize) -> usize {
        self.story
            .model
            .as_ref()
            .and_then(|model| model.flows.get(row))
            .map_or(0, |range| range.len.saturating_sub(1))
    }

    /// The dot that is the Tab stop of the flow map.
    pub(crate) fn story_active_dot(&self) -> (usize, usize) {
        self.story.grid.active()
    }

    /// The role and label of a dot of the flow map.
    pub(crate) fn story_dot_node(
        &self,
        (row, col): (usize, usize),
        step: usize,
        cx: &mut Context<Self>,
    ) -> (Option<Role>, Option<String>) {
        use gpui::Element as _;

        let Some(model) = self.story.model.clone() else {
            return (None, None);
        };
        let colors = cx.theme().colors().clone();
        let Some(dot) = self.story_dot(&model, (row, col), step, &colors, cx) else {
            return (None, None);
        };
        let mut node = gpui::accesskit::Node::new(Role::Unknown);

        dot.write_a11y_info(&mut node);

        (dot.a11y_role(), node.label().map(str::to_owned))
    }
}
