use gpui::{AnyElement, App, Bounds, Hsla, Pixels, Window, canvas, div, fill, point, px, size};

use crate::component::{Component, example, example_group};
use crate::prelude::*;

const LANE_GAP: f32 = 18.;
const FIRST_LANE_X: f32 = 16.;
const RAIL_PADDING: f32 = 36.;
const DOT_SIZE: f32 = 12.;
const DOT_CENTER_Y: f32 = 23.;
const LINE_WIDTH: f32 = 2.;
const ELBOW_VERTICAL_END: f32 = 13.;
const ELBOW_HORIZONTAL_Y: f32 = 11.;

/// The width of the rail for `lanes` lanes.
pub fn lane_rail_width(lanes: usize) -> Pixels {
    px(RAIL_PADDING + lane_count(lanes.saturating_sub(1)) * LANE_GAP)
}

fn lane_count(count: usize) -> f32 {
    f32::from(u8::try_from(count).unwrap_or(u8::MAX))
}

fn lane_x(lane: usize) -> f32 {
    FIRST_LANE_X + lane_count(lane) * LANE_GAP
}

/// One step row's part of the lane rail: a guide for every lane, the line of the step's
/// lane, its dot and, when the lane changes from the step before, an elbow. Each row
/// paints its own part, so rows of different heights draw one continuous rail.
///
/// It is decoration: no role, no label, and it adds no accessibility node.
#[derive(IntoElement)]
#[must_use]
pub struct LaneRail {
    lanes: usize,
    lane: usize,
    previous: Option<usize>,
    last: bool,
    /// A row that is not a step: no dot, no elbow.
    through: bool,
    /// The lane's line shows. A step always has it.
    line: bool,
}

impl LaneRail {
    /// `lanes` lanes (1..=8), this step in `lane`.
    pub fn new(lanes: usize, lane: usize) -> Self {
        Self {
            lanes,
            lane,
            previous: None,
            last: false,
            through: false,
            line: true,
        }
    }

    /// The rail through a row that is not a step: the guides and, when `lane` is set, that
    /// lane's line through the full height. No dot, no elbow.
    pub fn through(lanes: usize, lane: Option<usize>) -> Self {
        Self {
            lanes,
            lane: lane.unwrap_or(0),
            previous: None,
            last: false,
            through: true,
            line: lane.is_some(),
        }
    }

    /// The lane of the step before; `None` for the first step.
    pub fn previous(mut self, lane: Option<usize>) -> Self {
        self.previous = lane;
        self
    }

    /// The last step: the line ends at its dot.
    pub fn last(mut self, last: bool) -> Self {
        self.last = last;
        self
    }
}

impl RenderOnce for LaneRail {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.theme().colors();
        let (guide, elbow_color, lane_color) = (colors.soft, colors.faint, colors.lane(self.lane));
        let Self {
            lanes,
            lane,
            previous,
            last,
            through,
            line,
        } = self;

        canvas(
            |_, _, _| (),
            move |bounds, (), window, _| {
                let rect = |left: f32, top: f32, width: f32, height: f32, color: Hsla| {
                    let origin = point(bounds.origin.x + px(left), bounds.origin.y + px(top));
                    fill(Bounds::new(origin, size(px(width), px(height))), color)
                };
                let height = f32::from(bounds.size.height);

                for index in 0..lanes {
                    window.paint_quad(rect(lane_x(index), 0., 1., height, guide));
                }

                if through {
                    if line {
                        window.paint_quad(rect(
                            lane_x(lane) - 1.,
                            0.,
                            LINE_WIDTH,
                            height,
                            lane_color,
                        ));
                    }

                    return;
                }

                let elbow = previous.filter(|previous| *previous != lane);

                if let Some(previous) = elbow {
                    let (from, to) = (lane_x(previous), lane_x(lane));
                    let left = from.min(to) - 1.;
                    let width = from.max(to) + 1. - left;

                    window.paint_quad(rect(
                        from - 1.,
                        0.,
                        LINE_WIDTH,
                        ELBOW_VERTICAL_END,
                        elbow_color,
                    ));
                    window.paint_quad(rect(
                        left,
                        ELBOW_HORIZONTAL_Y,
                        width,
                        LINE_WIDTH,
                        elbow_color,
                    ));
                }

                let line_top = if previous.is_none() {
                    DOT_CENTER_Y
                } else if elbow.is_some() {
                    ELBOW_HORIZONTAL_Y
                } else {
                    0.
                };
                let line_bottom = if last { DOT_CENTER_Y } else { height };

                window.paint_quad(rect(
                    lane_x(lane) - 1.,
                    line_top,
                    LINE_WIDTH,
                    (line_bottom - line_top).max(0.),
                    lane_color,
                ));

                window.paint_quad(
                    rect(
                        lane_x(lane) - DOT_SIZE / 2.,
                        DOT_CENTER_Y - DOT_SIZE / 2.,
                        DOT_SIZE,
                        DOT_SIZE,
                        lane_color,
                    )
                    .corner_radii(px(DOT_SIZE / 2.)),
                );
            },
        )
        .w(lane_rail_width(lanes))
        .h_full()
    }
}

impl Component for LaneRail {
    fn name() -> &'static str {
        "LaneRail"
    }

    fn preview(_window: &mut Window, _cx: &mut App) -> AnyElement {
        let row = |height: f32, rail: LaneRail| div().h(px(height)).child(rail).into_any_element();

        v_flex()
            .gap_6()
            .child(example_group(
                "Lane rail",
                [example(
                    "3 lanes, lane change",
                    v_flex()
                        .child(row(48., LaneRail::new(3, 0)))
                        .child(row(64., LaneRail::new(3, 0).previous(Some(0))))
                        .child(row(48., LaneRail::new(3, 2).previous(Some(0))))
                        .child(row(40., LaneRail::through(3, Some(2))))
                        .child(row(48., LaneRail::new(3, 1).previous(Some(2)).last(true))),
                )],
            ))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Context, Render, TestAppContext};

    use super::*;

    struct Harness;

    impl Render for Harness {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            v_flex()
                .child(div().h(px(40.)).child(LaneRail::new(1, 0).last(true)))
                .child(
                    div()
                        .h(px(72.))
                        .child(LaneRail::new(3, 1).previous(Some(1))),
                )
                .child(
                    div()
                        .h(px(48.))
                        .child(LaneRail::new(3, 2).previous(Some(0))),
                )
                .child(div().h(px(96.)).child(LaneRail::through(3, Some(2))))
                .child(div().h(px(30.)).child(LaneRail::through(3, None)))
                .child(
                    div()
                        .h(px(48.))
                        .child(LaneRail::new(8, 7).previous(Some(2)).last(true)),
                )
        }
    }

    #[test]
    fn the_rail_is_36_px_plus_18_px_per_extra_lane() {
        assert_eq!(lane_rail_width(1), px(36.));
        assert_eq!(lane_rail_width(3), px(72.));
        assert_eq!(lane_rail_width(8), px(162.));
    }

    #[test]
    fn a_rail_through_a_row_has_a_line_only_when_it_has_a_lane() {
        let with_lane = LaneRail::through(3, Some(1));
        let without = LaneRail::through(3, None);

        assert!(with_lane.through && with_lane.line);
        assert!(without.through && !without.line);
        assert!(!LaneRail::new(3, 1).through);
    }

    #[gpui::test]
    fn a_rail_adds_no_accessibility_node(cx: &mut TestAppContext) {
        use gpui::{Element as _, RenderOnce as _};

        cx.update(crate::theme::init);
        let (_, cx) = cx.add_window_view(|_, _| Harness);

        let roles = cx.update(|window, cx| {
            [
                LaneRail::new(3, 1)
                    .render(window, cx)
                    .into_element()
                    .a11y_role(),
                LaneRail::through(3, Some(1))
                    .render(window, cx)
                    .into_element()
                    .a11y_role(),
            ]
        });

        assert_eq!(roles, [None, None]);
    }

    #[gpui::test]
    fn rails_in_rows_of_different_heights_render(cx: &mut TestAppContext) {
        cx.update(crate::theme::init);

        let (_, cx) = cx.add_window_view(|_, _| Harness);
        cx.run_until_parked();
    }
}
