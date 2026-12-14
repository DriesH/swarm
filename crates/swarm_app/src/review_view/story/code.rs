//! The code of an open step: its blocks, lines, notes, tests and actions.

use std::path::Path;
use std::sync::Arc;

use gpui::{AnyElement, Context, FontWeight, Role, div, px};
use swarm_protocol::{DiffHunk, DiffLineKind, DiffSide, STORY_BLOCK_ROWS};
use swarm_ui::ThemeColors;
use swarm_ui::prelude::*;

use super::super::highlight::FileHighlights;
use super::super::{
    LINE_HEIGHT, ReviewView, SIGN_WIDTH, code_text, colored_text, hunk_text, line_label,
    line_style, line_text,
};
use super::{BlockNote, CHANGED_BAR, Item, NUMBER_COLUMN, TEXT_WIDTH, caption, mono, text};
use crate::markdown;
use crate::review_model::thousands;
use crate::story_model::StoryModel;

fn note_text(note: BlockNote) -> String {
    match note {
        BlockNote::Binary => "Binary file".to_owned(),
        BlockNote::Mode(old, new) => format!("Mode {old:o} \u{2192} {new:o}"),
        BlockNote::Deleted => "File deleted".to_owned(),
        BlockNote::Cut => format!(
            "Cut at {} lines",
            thousands(u32::try_from(STORY_BLOCK_ROWS).unwrap_or(u32::MAX))
        ),
    }
}

/// The file name and the `path:line` or `path` of a block header.
fn block_title(path: &str, lines: Option<(u32, u32)>) -> (String, String) {
    let name = path.rsplit('/').next().unwrap_or(path).to_owned();
    let place = match lines {
        Some((first, _)) => format!("{path}:{first}"),
        None => path.to_owned(),
    };

    (name, place)
}

/// How far an item of an open step sits below the one before.
pub(super) fn item_top(item: Item) -> f32 {
    match item {
        Item::What(_) => 4.,
        Item::CodeCaption(_) => 18.,
        Item::TestsCaption(_) | Item::Actions(_) => 10.,
        _ => 0.,
    }
}

pub(super) fn item_bottom(item: Item) -> f32 {
    match item {
        Item::CodeCaption(_)
        | Item::TestsCaption(_)
        | Item::BlockEnd(_)
        | Item::Folded { .. }
        | Item::Test { .. } => 8.,
        Item::Actions(_) => 20.,
        _ => 0.,
    }
}

impl ReviewView {
    /// One item of an open step.
    pub(super) fn open_item(
        &mut self,
        item: Item,
        index: usize,
        model: &StoryModel,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match item {
            Item::Header | Item::Step(_) => div().into_any_element(),
            Item::What(step) => {
                let what = self.story.parsed.whats.get(step).cloned();

                v_flex()
                    .gap(px(6.))
                    .child(caption(("story-caption", index), "What happens", colors))
                    .children(what.map(|what| {
                        div()
                            .max_w(px(TEXT_WIDTH))
                            .child(markdown::render(&what, false, colors))
                    }))
                    .into_any_element()
            }
            Item::CodeCaption(_) => {
                caption(("story-caption", index), "Code", colors).into_any_element()
            }
            Item::TestsCaption(_) => {
                caption(("story-caption", index), "Tests", colors).into_any_element()
            }
            Item::BlockHeader { step, block } => block_header(step, block, index, model, colors),
            Item::Hunk { step, block, hunk } => hunk_item(step, block, hunk, index, model, colors),
            Item::Line {
                step,
                block,
                hunk,
                line,
                old,
                new,
            } => self.code_line(
                (step, block, hunk, line),
                (old, new),
                index,
                (model, colors),
                cx,
            ),
            Item::Note { note, .. } => block_frame(
                h_flex()
                    .id(("story-note", index))
                    .h(px(30.))
                    .px(px(12.))
                    .child(
                        Label::new(note_text(note))
                            .size(LabelSize::Small)
                            .color(Color::Faint)
                            .accessible(("story-note-text", index)),
                    ),
                false,
                false,
                colors,
            ),
            Item::BlockEnd(_) => block_frame(div().h(px(4.)), false, true, colors),
            Item::Folded { step, block, other } => {
                folded_block(step, block, other, index, model, colors, cx)
            }
            Item::Test { step, test } => {
                let Some(data) = model.step(step).and_then(|data| data.tests.get(test)) else {
                    return div().into_any_element();
                };
                let place = format!("{}:{}", data.path, data.line);

                v_flex()
                    .id(("story-test", index))
                    .role(Role::Group)
                    .aria_label(format!("{}, {place}", data.name))
                    .gap(px(2.))
                    .child(text(13.).child(data.name.clone()))
                    .child(mono(11.).text_color(colors.faint).child(place))
                    .into_any_element()
            }
            Item::Actions(step) => {
                let reviewed = model.is_reviewed(step);
                let view = cx.entity();

                Button::new(
                    ("story-mark", step),
                    if reviewed {
                        "Mark as not reviewed"
                    } else {
                        "Mark as reviewed"
                    },
                )
                .variant(if reviewed {
                    ButtonVariant::Secondary
                } else {
                    ButtonVariant::Primary
                })
                .debug_selector(move || format!("story-mark-{step}"))
                .on_click(move |_, _, cx| {
                    view.update(cx, |this, cx| this.story_set_reviewed(step, !reviewed, cx));
                })
                .into_any_element()
            }
        }
    }

    /// A line of a block: its number, sign and text, and the bar and tint of a change.
    fn code_line(
        &mut self,
        (step, block, hunk, line): (usize, usize, usize, usize),
        (old, new): (u32, u32),
        index: usize,
        (model, colors): (&StoryModel, &ThemeColors),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let data = model.code(step).and_then(|code| code.blocks.get(block));
        let Some(row) = data
            .and_then(|data| data.hunks.get(hunk))
            .and_then(|hunk| hunk.lines.get(line))
        else {
            return div().into_any_element();
        };
        let path = data.map_or("", |data| data.path.as_str());

        let (side, number) = if row.kind == DiffLineKind::Deleted {
            (DiffSide::Old, old)
        } else {
            (DiffSide::New, new)
        };
        let code = self.highlights_of(path, cx);
        let (text_color, tint, sign) = line_style(row.kind, colors);
        let bar = match row.kind {
            DiffLineKind::Added => Some(colors.add),
            DiffLineKind::Deleted => Some(colors.del),
            _ => None,
        };
        let (code_color, text) = match colored_text(row, side, number, code.as_deref(), colors) {
            Some(styled) => (colors.fg, styled.into_any_element()),
            None => (text_color, line_text(row).into_any_element()),
        };

        let shown = if number == 0 {
            String::new()
        } else {
            number.to_string()
        };

        let element = code_text()
            .id(("story-line", index))
            .role(Role::Label)
            .aria_label(line_label(row.kind, number, &row.text))
            .relative()
            .flex()
            .items_start()
            .w_full()
            .min_h(px(LINE_HEIGHT))
            .bg(tint.unwrap_or(colors.term))
            .when_some(bar, |row, color| {
                row.child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left_0()
                        .w(px(CHANGED_BAR))
                        .bg(color),
                )
            })
            .child(
                div()
                    .w(px(NUMBER_COLUMN))
                    .flex_none()
                    .text_right()
                    .pr(px(6.))
                    .text_color(colors.faint)
                    .child(shown),
            )
            .child(
                div()
                    .w(px(SIGN_WIDTH))
                    .flex_none()
                    .text_color(text_color)
                    .child(sign),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(code_color)
                    .child(text),
            );

        block_frame(element, false, false, colors)
    }

    /// The syntax colors of a file of the Merged diff, when the story's block names one.
    fn highlights_of(&mut self, path: &str, cx: &mut Context<Self>) -> Option<Arc<FileHighlights>> {
        let file = self
            .diff()?
            .files
            .iter()
            .position(|file| file.path == Path::new(path))?;

        self.colors_of(file, cx)
    }
}

/// One row of a code block: its sides, and its rounded ends on the first and last row.
fn block_frame(
    content: impl IntoElement,
    top: bool,
    bottom: bool,
    colors: &ThemeColors,
) -> AnyElement {
    div()
        .bg(colors.term)
        .border_color(colors.line)
        .border_l_1()
        .border_r_1()
        .when(top, |frame| {
            frame.border_t_1().rounded_t(px(8.)).overflow_hidden()
        })
        .when(bottom, |frame| {
            frame.border_b_1().rounded_b(px(8.)).overflow_hidden()
        })
        .child(content)
        .into_any_element()
}

fn block_header(
    step: usize,
    block: usize,
    index: usize,
    model: &StoryModel,
    colors: &ThemeColors,
) -> AnyElement {
    let Some(data) = model.code(step).and_then(|code| code.blocks.get(block)) else {
        return div().into_any_element();
    };
    let (name, place) = block_title(&data.path, data.lines);

    block_frame(
        v_flex()
            .child(
                h_flex()
                    .id(("story-block", index))
                    .role(Role::Group)
                    .aria_label(format!("Code, {place}"))
                    .h(px(34.))
                    .gap(px(10.))
                    .px(px(12.))
                    .bg(colors.panel)
                    .border_b_1()
                    .border_color(colors.line)
                    .child(mono(12.).font_weight(FontWeight::SEMIBOLD).child(name))
                    .child(div().flex_1())
                    .child(mono(11.).text_color(colors.faint).child(place)),
            )
            .child(div().h(px(4.))),
        true,
        false,
        colors,
    )
}

fn hunk_item(
    step: usize,
    block: usize,
    hunk: usize,
    index: usize,
    model: &StoryModel,
    colors: &ThemeColors,
) -> AnyElement {
    let Some(data) = model
        .code(step)
        .and_then(|code| code.blocks.get(block))
        .and_then(|data| data.hunks.get(hunk))
    else {
        return div().into_any_element();
    };

    block_frame(
        code_text()
            .id(("story-hunk", index))
            .px(px(12.))
            .bg(colors.soft)
            .text_color(colors.faint)
            .whitespace_nowrap()
            .overflow_hidden()
            .child(hunk_text(index, hunk_header(data))),
        false,
        false,
        colors,
    )
}

fn hunk_header(hunk: &DiffHunk) -> String {
    format!(
        "@@ -{},{} +{},{} @@ {}",
        hunk.old_start, hunk.old_lines, hunk.new_start, hunk.new_lines, hunk.section
    )
}

/// A block of code that another reviewed step already shows: one row and a Show button.
fn folded_block(
    step: usize,
    block: usize,
    other: usize,
    index: usize,
    model: &StoryModel,
    colors: &ThemeColors,
    cx: &mut Context<ReviewView>,
) -> AnyElement {
    let (Some(data), Some(at)) = (
        model.code(step).and_then(|code| code.blocks.get(block)),
        model.steps.get(other),
    ) else {
        return div().into_any_element();
    };
    let (name, _) = block_title(&data.path, data.lines);
    let flow = model
        .story
        .flows
        .get(at.flow)
        .map_or("", |flow| flow.title.as_str());
    let view = cx.entity();

    h_flex()
        .id(("story-folded", index))
        .h(px(36.))
        .gap(px(10.))
        .px(px(12.))
        .border_1()
        .border_color(colors.line)
        .rounded(px(8.))
        .bg(colors.panel)
        .child(
            Icon::new(IconName::Check)
                .size(IconSize::XSmall)
                .color(Color::Ok)
                .accessible(("story-folded-check", index), "Reviewed"),
        )
        .child(
            mono(12.)
                .font_weight(FontWeight::SEMIBOLD)
                .child(name.clone()),
        )
        .child(
            text(12.)
                .text_color(colors.muted)
                .child(format!("Reviewed in {flow} #{}", at.step + 1)),
        )
        .child(div().flex_1())
        .child(
            Button::new(("story-show", index), "Show")
                .accessible_label(format!("Show {name}"))
                .debug_selector(move || format!("story-show-{step}-{block}"))
                .on_click(move |_, _, cx| {
                    view.update(cx, |this, cx| this.story_show_block(step, block, cx));
                }),
        )
        .into_any_element()
}
