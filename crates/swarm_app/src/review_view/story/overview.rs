//! The Overview page of the Story mode: the title and facts, the flow map, the side panel,
//! and the Other changes row of the left column.

use gpui::{
    AnyElement, ClickEvent, Context, Div, FontWeight, KeyDownEvent, Role, SharedString, Stateful,
    Window, div, px, relative,
};
use swarm_ui::a11y::accessible;
use swarm_ui::prelude::*;
use swarm_ui::styles::focus_ring;
use swarm_ui::{ThemeColors, Tooltip};

use super::{PAGE_PADDING, Page, TEXT_WIDTH, caption, mono, text};
use crate::markdown;
use crate::review_model::plural;
use crate::review_view::ReviewView;
use crate::story_model::StoryModel;

/// Width of the side panel.
const ASIDE_WIDTH: f32 = 320.;
/// Space between the main column and the side panel.
const COLUMN_GAP: f32 = 28.;
/// The share of the map's width that the flow titles take.
const TITLE_SHARE: f32 = 0.34;
/// Width of the Reviewed column of the map.
const REVIEWED_WIDTH: f32 = 96.;
/// The side of a dot's target.
const DOT_TARGET: f32 = 24.;

fn count(number: usize, one: &str, many: &str) -> String {
    plural(u32::try_from(number).unwrap_or(u32::MAX), one, many)
}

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

        let facts = format!(
            "{} \u{b7} {} \u{b7} {} \u{b7} {}",
            model.short_commit(),
            count(model.flows.len(), "flow", "flows"),
            count(model.steps.len(), "step", "steps"),
            count(model.file_count(), "file", "files"),
        );

        let main = v_flex()
            .flex_1()
            .min_w_0()
            .gap(px(16.))
            .child(
                text(24.)
                    .id("story-title")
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
            .px(px(PAGE_PADDING))
            .py(px(24.))
            .child(
                h_flex()
                    .items_start()
                    .gap(px(COLUMN_GAP))
                    .child(main)
                    .child(Self::story_aside(model, colors, cx)),
            )
            .into_any_element()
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
                cell.w(relative(TITLE_SHARE)).flex_none()
            }
        };
        let lane_heads = (0..lanes).map(|lane| {
            let label = model
                .story
                .lanes
                .get(lane)
                .map(|data| data.label.clone())
                .unwrap_or_default();

            cell(("story-map-lane", lane), Role::ColumnHeader)
                .flex_1()
                .px(px(10.))
                .py(px(10.))
                .child(
                    h_flex()
                        .gap(px(6.))
                        .child(
                            div()
                                .size(px(8.))
                                .flex_none()
                                .rounded_full()
                                .bg(colors.lane(lane)),
                        )
                        .child(text(12.).font_weight(FontWeight::MEDIUM).child(label)),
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
            .map(|flow| self.map_row(model, flow, lanes, colors, cx))
            .collect();

        card("story-flow-map", colors)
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
            .child(header)
            .children(rows)
    }

    fn map_row(
        &self,
        model: &StoryModel,
        flow: usize,
        lanes: usize,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let (done, size) = model.flow_progress(flow);
        let order = model.map_order(flow);
        let accent = colors.accent;

        let flow_title = model
            .story
            .flows
            .get(flow)
            .map_or("", |data| data.title.as_str())
            .to_owned();

        let title = accessible(
            div().id(("story-map-flow", flow)),
            Role::Button,
            model.flow_label(flow),
        )
        .debug_selector(move || format!("story-map-flow-{flow}"))
        .focusable()
        .tab_stop(true)
        .cursor_pointer()
        .min_w_0()
        .rounded(px(4.))
        .focus_visible(move |style| focus_ring(style, accent))
        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
            this.story_open_page(Page::Flow(flow), cx);
            window.focus(&this.story.focus, cx);
        }))
        .child(text(13.5).font_weight(FontWeight::MEDIUM).child(flow_title));

        let cells = (0..lanes).map(|lane| {
            let dots = order
                .iter()
                .enumerate()
                .filter(|(_, step)| model.steps.get(**step).is_some_and(|at| at.lane == lane))
                .filter_map(|(col, step)| self.story_dot(model, (flow, col), *step, colors, cx))
                .collect::<Vec<_>>();

            cell(("story-map-cell", flow * lanes + lane), Role::Cell)
                .flex_1()
                .px(px(6.))
                .py(px(8.))
                .child(h_flex().w_full().flex_wrap().children(dots))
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
                    .w(relative(TITLE_SHARE))
                    .flex_none()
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

    /// The side panel: the other changes and the facts of the story.
    fn story_aside(
        model: &StoryModel,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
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
                        count(others.len(), "file", "files")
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
            .children(other)
            .child(
                v_flex()
                    .gap(px(12.))
                    .child(caption(("story-caption", 2), "Story", colors))
                    .child(card("story-facts", colors).children(fact_rows)),
            )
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
        .child(
            text(11.)
                .flex_none()
                .px(px(8.))
                .py(px(1.))
                .rounded_full()
                .font_weight(FontWeight::MEDIUM)
                .text_color(colors.muted)
                .bg(soft)
                .child(SharedString::from(reason.to_owned())),
        )
    }

    /// The divider and the Other changes row of the left column. `None` without other changes.
    pub(super) fn other_nav_row(
        model: &StoryModel,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let first = model.story.other.first()?.path.clone();
        let files = count(model.story.other.len(), "file", "files");
        let (soft, accent) = (colors.soft, colors.accent);

        let row = accessible(
            div().id("story-other-row"),
            Role::Button,
            format!("Other changes, {files}"),
        )
        .debug_selector(|| "story-other-row".to_owned())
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
        .child(
            text(13.)
                .flex_1()
                .text_color(colors.muted)
                .child("Other changes"),
        )
        .child(mono(11.).text_color(colors.faint).child(files));

        Some(
            v_flex()
                .px(px(8.))
                .child(div().h(px(1.)).mx(px(8.)).my(px(12.)).bg(colors.line))
                .child(row)
                .into_any_element(),
        )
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
