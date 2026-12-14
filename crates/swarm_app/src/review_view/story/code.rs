//! The code of an open step: its blocks, lines, notes, tests and actions.

use std::path::Path;
use std::sync::Arc;

use gpui::{AnyElement, Context, FontWeight, Role, SharedString, div, px};
use swarm_protocol::{DiffHunk, DiffLineKind, DiffSide, STORY_BLOCK_ROWS};
use swarm_ui::ThemeColors;
use swarm_ui::prelude::*;

use super::super::highlight::FileHighlights;
use super::super::{
    LINE_HEIGHT, ReviewView, SIGN_WIDTH, add_button, code_text, colored_text, comment_label,
    cursor_ring, hunk_text, line_label, line_style, line_text, number_cell, pick_cell,
    select_label,
};
use super::{
    BlockNote, CHANGED_BAR, Item, NUMBER_COLUMN, StoryLine, TEXT_WIDTH, caption, mono, text,
};
use crate::markdown;
use crate::review_model::thousands;
use crate::story_model::{FindingState, StoryModel};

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
        Item::Finding { .. } => 14.,
        Item::CodeCaption(_) => 18.,
        Item::TestsCaption(_) | Item::CommentsCaption(_) | Item::Actions(_) => 10.,
        _ => 0.,
    }
}

pub(super) fn item_bottom(item: Item) -> f32 {
    match item {
        Item::CodeCaption(_)
        | Item::TestsCaption(_)
        | Item::BlockEnd(_)
        | Item::Folded { .. }
        | Item::CommentsCaption(_)
        | Item::StepThread { .. }
        | Item::StepComposer(_)
        | Item::Test { .. } => 8.,
        Item::Actions(_) => 20.,
        _ => 0.,
    }
}

impl ReviewView {
    /// The name of the file a line comment is on.
    fn comment_file(&self, comment: usize) -> SharedString {
        self.input
            .as_ref()
            .and_then(|input| input.comments.get(comment))
            .and_then(|comment| comment.anchor.line())
            .and_then(|anchor| anchor.path.file_name())
            .map_or_else(SharedString::default, |name| {
                name.to_string_lossy().into_owned().into()
            })
    }

    /// One item of an open step.
    #[expect(
        clippy::too_many_lines,
        reason = "one flat match over the kinds of item reads best in one place"
    )]
    pub(super) fn open_item(
        &mut self,
        item: Item,
        index: usize,
        ring: bool,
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
            Item::Finding { finding, .. } => self.finding_item(finding, index, model, colors, cx),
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
                StoryLine {
                    step,
                    block,
                    hunk,
                    line,
                },
                (old, new),
                (index, ring),
                (model, colors),
                cx,
            ),
            Item::Thread { comment, .. } => {
                let name = self.comment_file(comment);
                let card = self.thread_card(comment, (&name, false), index, colors, cx);

                comment_frame(card, colors)
            }
            Item::Composer(_) => {
                let card = self.composer_card(false, colors, cx);

                comment_frame(card, colors)
            }
            Item::CommentsCaption(_) => {
                caption(("story-caption", index), "Comments", colors).into_any_element()
            }
            Item::StepThread { comment, .. } => self.thread_card(
                comment,
                (&SharedString::default(), false),
                index,
                colors,
                cx,
            ),
            Item::StepComposer(_) => self.composer_card(false, colors, cx),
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
                let (mark_view, comment_view) = (cx.entity(), cx.entity());

                h_flex()
                    .gap(px(8.))
                    .child(
                        Button::new(("story-comment", step), "Comment")
                            .variant(ButtonVariant::Secondary)
                            .debug_selector(move || format!("story-comment-{step}"))
                            .on_click(move |_, _, cx| {
                                comment_view
                                    .update(cx, |this, cx| this.story_comment_step(step, cx));
                            }),
                    )
                    .child(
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
                            mark_view.update(cx, |this, cx| {
                                this.story_set_reviewed(step, !reviewed, cx);
                            });
                        }),
                    )
                    .into_any_element()
            }
        }
    }

    /// A finding of the open step: a card with the title, the body and what to do, or one
    /// row once the user said it is not an issue.
    #[expect(
        clippy::too_many_lines,
        reason = "one flat element tree reads best in one place"
    )]
    fn finding_item(
        &mut self,
        finding: usize,
        index: usize,
        model: &StoryModel,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(data) = model.finding(finding) else {
            return div().into_any_element();
        };
        let state = model.finding_state(finding);
        let shown = self
            .story_state()
            .is_some_and(|task| task.shown_findings.contains(&finding));
        let title = data.title.clone();
        let view = cx.entity();
        let button = |name: &'static str, label: &'static str| {
            Button::new((name, index), label)
                .accessible_label(format!("{label}, {title}"))
                .debug_selector(move || format!("{name}-{finding}"))
        };

        let raise = |variant: ButtonVariant| {
            let view = view.clone();

            button("story-finding-raise", "Raise it")
                .variant(variant)
                .on_click(move |_, _, cx| {
                    view.update(cx, |this, cx| this.story_raise_finding(finding, cx));
                })
        };

        if state == FindingState::Dismissed && !shown {
            let show_view = view.clone();

            return h_flex()
                .id(("story-finding", index))
                .role(Role::Group)
                .aria_label(model.finding_label(finding))
                .debug_selector(move || format!("story-finding-{finding}"))
                .h(px(36.))
                .gap(px(10.))
                .px(px(12.))
                .border_1()
                .border_color(colors.line)
                .rounded(px(8.))
                .bg(colors.panel)
                .child(
                    Icon::new(IconName::Flag)
                        .size(IconSize::XSmall)
                        .color(Color::Faint),
                )
                .child(
                    text(13.)
                        .min_w_0()
                        .truncate()
                        .text_color(colors.muted)
                        .child(data.title.clone()),
                )
                .child(
                    text(12.)
                        .flex_none()
                        .text_color(colors.faint)
                        .child("Not an issue"),
                )
                .child(div().flex_1())
                .child(raise(ButtonVariant::Secondary))
                .child(
                    button("story-finding-show", "Show").on_click(move |_, _, cx| {
                        show_view.update(cx, |this, cx| {
                            this.story_show_finding_card(finding, true, cx);
                        });
                    }),
                )
                .into_any_element();
        }

        let status = match state {
            FindingState::ToDecide => None,
            FindingState::Raised => Some(Tag::new("Raised").tone(TagTone::Ok)),
            FindingState::Dismissed => Some(Tag::new("Not an issue")),
        };
        let range = model.finding_range(finding);
        let body = self.story.parsed.findings.get(finding).cloned();

        let header = h_flex()
            .gap(px(8.))
            .child(
                Icon::new(IconName::Flag)
                    .size(IconSize::XSmall)
                    .color(Color::Warn),
            )
            .child(
                text(12.)
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(colors.warn)
                    .child("Finding"),
            )
            .children(status)
            .child(div().flex_1())
            .children(range.map(|range| {
                mono(11.)
                    .min_w_0()
                    .truncate()
                    .text_color(colors.faint)
                    .child(range)
            }));

        let actions = match state {
            FindingState::ToDecide => {
                let dismiss_view = view.clone();

                Some(
                    h_flex()
                        .gap(px(8.))
                        .mt(px(2.))
                        .child(raise(ButtonVariant::Primary))
                        .child(
                            button("story-finding-dismiss", "Not an issue")
                                .variant(ButtonVariant::Secondary)
                                .on_click(move |_, _, cx| {
                                    dismiss_view.update(cx, |this, cx| {
                                        this.story_set_dismissed(finding, true, cx);
                                    });
                                }),
                        ),
                )
            }
            FindingState::Dismissed => {
                let undo_view = view.clone();

                Some(
                    h_flex()
                        .gap(px(8.))
                        .mt(px(2.))
                        .child(raise(ButtonVariant::Primary))
                        .child(
                            button("story-finding-undo", "Undo")
                                .variant(ButtonVariant::Secondary)
                                .on_click(move |_, _, cx| {
                                    undo_view.update(cx, |this, cx| {
                                        this.story_set_dismissed(finding, false, cx);
                                    });
                                }),
                        ),
                )
            }
            FindingState::Raised => None,
        };

        v_flex()
            .id(("story-finding", index))
            .role(Role::Group)
            .aria_label(model.finding_label(finding))
            .debug_selector(move || format!("story-finding-{finding}"))
            .relative()
            .overflow_hidden()
            .gap(px(8.))
            .py(px(12.))
            .pl(px(17.))
            .pr(px(14.))
            .border_1()
            .border_color(colors.line)
            .rounded(px(8.))
            .bg(colors.panel)
            .child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left_0()
                    .w(px(3.))
                    .bg(colors.warn),
            )
            .child(header)
            .child(
                text(14.)
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(data.title.clone()),
            )
            .children(body.map(|body| {
                div().max_w(px(TEXT_WIDTH)).child(markdown::render_in(
                    &body,
                    false,
                    colors,
                    (13.5, colors.muted),
                ))
            }))
            .children(actions)
            .into_any_element()
    }

    /// A line of a block: its number, sign and text, and the bar and tint of a change.
    fn code_line(
        &mut self,
        at: StoryLine,
        (old, new): (u32, u32),
        (index, ring): (usize, bool),
        (model, colors): (&StoryModel, &ThemeColors),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let StoryLine {
            step,
            block,
            hunk,
            line,
        } = at;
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
        let flagged = new > 0
            && model
                .finding_lines(step, block)
                .iter()
                .any(|(first, last)| (*first..=*last).contains(&new));
        let tint = if flagged { Some(colors.warn_bg) } else { tint };
        let bar = match row.kind {
            DiffLineKind::Added => Some(colors.add),
            DiffLineKind::Deleted => Some(colors.del),
            _ => None,
        };
        let (code_color, text) = match colored_text(row, side, number, code.as_deref(), colors) {
            Some(styled) => (colors.fg, styled.into_any_element()),
            None => (text_color, line_text(row).into_any_element()),
        };

        let commentable = row.kind != DiffLineKind::NoNewline && number > 0;
        let cursor = ring
            && self
                .story_state()
                .is_some_and(|state| state.cursor == Some(at));
        let group: SharedString = format!("story-line-{index}").into();
        let view = cx.entity();
        let (pick_view, add_view) = (view.clone(), view);
        let number_cell = number_cell(number, 6., colors).w(px(NUMBER_COLUMN));
        let pick_cell = if commentable {
            pick_cell(
                ("story-pick", index),
                number_cell,
                select_label(side, number),
                move |window, cx| {
                    let focus = pick_view.read(cx).story.focus.clone();

                    window.focus(&focus, cx);
                    pick_view.update(cx, |this, cx| this.story_set_cursor(at, cx));
                },
            )
            .into_any_element()
        } else {
            number_cell.into_any_element()
        };
        let add = add_button(
            ("story-add", index),
            comment_label(side, number),
            &group,
            NUMBER_COLUMN,
            move |_, cx| add_view.update(cx, |this, cx| this.story_comment_row(at, cx)),
        );

        let element = code_text()
            .id(("story-line", index))
            .role(Role::Label)
            .aria_label(line_label(row.kind, number, &row.text))
            .aria_selected(cursor)
            .when(cursor, StatefulInteractiveElement::aria_active_descendant)
            .group(group.clone())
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
            .child(pick_cell)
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
            )
            .when(commentable, |row| row.child(add))
            .when(cursor, |row| cursor_ring(row, colors));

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

/// A comment or the comment box under a row of code, inside the block's frame.
fn comment_frame(card: AnyElement, colors: &ThemeColors) -> AnyElement {
    block_frame(
        div()
            .pl(px(NUMBER_COLUMN))
            .pr(px(14.))
            .pt(px(6.))
            .pb(px(8.))
            .child(card),
        false,
        false,
        colors,
    )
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
