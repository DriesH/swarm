use gpui::{
    AnyElement, App, ElementId, Hsla, Pixels, Role, SharedString, Transformation, Window, div, px,
    radians, svg,
};

use crate::component::{Component, example, example_group};
use crate::prelude::*;

/// Icons from the design mockups, as inline 24×24 SVGs. GPUI draws an SVG as
/// a mask in the element's text color, so the stroke and fill color here do
/// not matter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IconName {
    Agent,
    Alert,
    Bee,
    Book,
    Branch,
    Check,
    ChevronDown,
    ChevronRight,
    ChevronUp,
    ClaudeCode,
    Clock,
    Close,
    Codex,
    Diff,
    Download,
    Expand,
    ExternalLink,
    Feedback,
    File,
    Flag,
    Folder,
    Lock,
    Minimize,
    Minus,
    Plus,
    PlusSquare,
    PullRequest,
    PullRequestDraft,
    Restore,
    Search,
    Settings,
    Sidebar,
    Tab,
    Terminal,
    User,
}

macro_rules! stroke_icon {
    ($width:literal, $body:literal) => {
        concat!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width=""##,
            $width,
            r##"" stroke-linecap="round" stroke-linejoin="round">"##,
            $body,
            "</svg>"
        )
    };
}

macro_rules! fill_icon {
    ($path:literal) => {
        concat!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path fill="#000" fill-rule="evenodd" clip-rule="evenodd" d=""##,
            $path,
            r##""/></svg>"##
        )
    };
}

impl IconName {
    pub const ALL: [Self; 35] = [
        Self::Agent,
        Self::Alert,
        Self::Bee,
        Self::Book,
        Self::Branch,
        Self::Check,
        Self::ChevronDown,
        Self::ChevronRight,
        Self::ChevronUp,
        Self::ClaudeCode,
        Self::Clock,
        Self::Close,
        Self::Codex,
        Self::Diff,
        Self::Download,
        Self::Expand,
        Self::ExternalLink,
        Self::Feedback,
        Self::File,
        Self::Flag,
        Self::Folder,
        Self::Lock,
        Self::Minimize,
        Self::Minus,
        Self::Plus,
        Self::PlusSquare,
        Self::PullRequest,
        Self::PullRequestDraft,
        Self::Restore,
        Self::Search,
        Self::Settings,
        Self::Sidebar,
        Self::Tab,
        Self::Terminal,
        Self::User,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Alert => "alert",
            Self::Bee => "bee",
            Self::Book => "book",
            Self::Branch => "branch",
            Self::Check => "check",
            Self::ChevronDown => "chevron_down",
            Self::ChevronRight => "chevron_right",
            Self::ChevronUp => "chevron_up",
            Self::ClaudeCode => "claude_code",
            Self::Clock => "clock",
            Self::Close => "close",
            Self::Codex => "codex",
            Self::Diff => "diff",
            Self::Download => "download",
            Self::Expand => "expand",
            Self::ExternalLink => "external_link",
            Self::Feedback => "feedback",
            Self::File => "file",
            Self::Flag => "flag",
            Self::Folder => "folder",
            Self::Lock => "lock",
            Self::Minimize => "minimize",
            Self::Minus => "minus",
            Self::Plus => "plus",
            Self::PlusSquare => "plus_square",
            Self::PullRequest => "pull_request",
            Self::PullRequestDraft => "pull_request_draft",
            Self::Restore => "restore",
            Self::Search => "search",
            Self::Settings => "settings",
            Self::Sidebar => "sidebar",
            Self::Tab => "tab",
            Self::Terminal => "terminal",
            Self::User => "user",
        }
    }

    pub fn svg(self) -> &'static str {
        match self {
            Self::Agent => stroke_icon!(
                "1.9",
                r#"<rect x="4" y="8" width="16" height="12" rx="3"/><path d="M12 4v4M9 13v1M15 13v1"/>"#
            ),
            Self::Alert => stroke_icon!(
                "2.2",
                r#"<path d="M10.3 3.9 1.8 18.5A2 2 0 0 0 3.5 21.5h17a2 2 0 0 0 1.7-3L13.7 3.9a2 2 0 0 0-3.4 0z"/><path d="M12 9v4M12 17h.01"/>"#
            ),
            Self::Bee => stroke_icon!(
                "2",
                r#"<path d="M12 9c-1.6-3.6-6.4-4.4-7.2-1.8C4.1 9.6 8 10.6 12 9z"/><path d="M12 9c1.6-3.6 6.4-4.4 7.2-1.8.7 2.4-3.2 3.4-7.2 1.8z"/><ellipse cx="12" cy="15" rx="4.5" ry="5.5"/><path d="M7.7 13.5h8.6M7.9 16.8h8.2M12 20.5V22"/>"#
            ),
            Self::Book => stroke_icon!(
                "1.9",
                r#"<path d="M4 5a2 2 0 0 1 2-2h13v16H6a2 2 0 0 0-2 2z"/><path d="M4 19V5M9 7h6"/>"#
            ),
            Self::Branch => stroke_icon!(
                "1.8",
                r#"<circle cx="6" cy="6" r="2.5"/><circle cx="6" cy="18" r="2.5"/><circle cx="18" cy="8" r="2.5"/><path d="M6 8.5v7M18 10.5c0 4-5 4-10 6"/>"#
            ),
            Self::Check => stroke_icon!("2.6", r#"<path d="m5 12 5 5 9-10"/>"#),
            Self::ChevronDown => stroke_icon!("2", r#"<path d="m6 9 6 6 6-6"/>"#),
            Self::ChevronRight => stroke_icon!("2", r#"<path d="m9 6 6 6-6 6"/>"#),
            Self::ChevronUp => stroke_icon!("2", r#"<path d="m6 15 6-6 6 6"/>"#),
            Self::ClaudeCode => fill_icon!(
                "M20.998 10.949H24v3.102h-3v3.028h-1.487V20H18v-2.921h-1.487V20H15v-2.921H9V20H7.488v-2.921H6V20H4.487v-2.921H3V14.05H0V10.95h3V5h17.998v5.949zM6 10.949h1.488V8.102H6v2.847zm10.51 0H18V8.102h-1.49v2.847z"
            ),
            Self::Clock => stroke_icon!(
                "1.8",
                r#"<circle cx="12" cy="12" r="8.5"/><path d="M12 7.5V12l3 2"/>"#
            ),
            Self::Close => stroke_icon!("2", r#"<path d="M6 6l12 12M18 6 6 18"/>"#),
            Self::Codex => fill_icon!(
                "M8.086.457a6.105 6.105 0 013.046-.415c1.333.153 2.521.72 3.564 1.7a.117.117 0 00.107.029c1.408-.346 2.762-.224 4.061.366l.063.03.154.076c1.357.703 2.33 1.77 2.918 3.198.278.679.418 1.388.421 2.126a5.655 5.655 0 01-.18 1.631.167.167 0 00.04.155 5.982 5.982 0 011.578 2.891c.385 1.901-.01 3.615-1.183 5.14l-.182.22a6.063 6.063 0 01-2.934 1.851.162.162 0 00-.108.102c-.255.736-.511 1.364-.987 1.992-1.199 1.582-2.962 2.462-4.948 2.451-1.583-.008-2.986-.587-4.21-1.736a.145.145 0 00-.14-.032c-.518.167-1.04.191-1.604.185a5.924 5.924 0 01-2.595-.622 6.058 6.058 0 01-2.146-1.781c-.203-.269-.404-.522-.551-.821a7.74 7.74 0 01-.495-1.283 6.11 6.11 0 01-.017-3.064.166.166 0 00.008-.074.115.115 0 00-.037-.064 5.958 5.958 0 01-1.38-2.202 5.196 5.196 0 01-.333-1.589 6.915 6.915 0 01.188-2.132c.45-1.484 1.309-2.648 2.577-3.493.282-.188.55-.334.802-.438.286-.12.573-.22.861-.304a.129.129 0 00.087-.087A6.016 6.016 0 015.635 2.31C6.315 1.464 7.132.846 8.086.457zm-.804 7.85a.848.848 0 00-1.473.842l1.694 2.965-1.688 2.848a.849.849 0 001.46.864l1.94-3.272a.849.849 0 00.007-.854l-1.94-3.393zm5.446 6.24a.849.849 0 000 1.695h4.848a.849.849 0 000-1.696h-4.848z"
            ),
            Self::Diff => stroke_icon!(
                "1.8",
                r#"<path d="M14 3H7a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V8z"/><path d="M14 3v5h5M12 11v6M9 14h6"/>"#
            ),
            Self::Download => stroke_icon!(
                "1.9",
                r#"<path d="M12 4v11M7.5 10.5 12 15l4.5-4.5M5 19h14"/>"#
            ),
            Self::Expand => {
                stroke_icon!("2", r#"<path d="M15 3h6v6M9 21H3v-6M21 3l-7 7M3 21l7-7"/>"#)
            }
            Self::ExternalLink => stroke_icon!(
                "1.8",
                r#"<path d="M14 4h6v6M20 4l-9 9M18 14v5a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1V7a1 1 0 0 1 1-1h5"/>"#
            ),
            Self::Feedback => stroke_icon!(
                "1.9",
                r#"<path d="M21 15a2 2 0 0 1-2 2H8l-5 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z"/><path d="M12 7v4M12 14h.01"/>"#
            ),
            Self::File => stroke_icon!(
                "1.8",
                r#"<path d="M14 3H7a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V8z"/><path d="M14 3v5h5"/>"#
            ),
            Self::Flag => stroke_icon!("1.8", r#"<path d="M5 21V4h11l-1.5 4L16 12H5"/>"#),
            Self::Folder => stroke_icon!(
                "1.8",
                r#"<path d="M3 7a2 2 0 0 1 2-2h4.2a2 2 0 0 1 1.5.7L12 7h7a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/>"#
            ),
            Self::Lock => stroke_icon!(
                "1.9",
                r#"<rect x="5" y="11" width="14" height="10" rx="2"/><path d="M8 11V8a4 4 0 0 1 8 0v3"/>"#
            ),
            Self::Minimize => stroke_icon!("2", r#"<path d="M5 18h14"/>"#),
            Self::Minus => stroke_icon!("1.8", r#"<path d="M5 12h14"/>"#),
            Self::Plus => stroke_icon!("1.8", r#"<path d="M12 5v14M5 12h14"/>"#),
            Self::PlusSquare => stroke_icon!(
                "1.8",
                r#"<rect x="3" y="3" width="18" height="18" rx="4"/><path d="M12 8v8M8 12h8"/>"#
            ),
            Self::PullRequest => stroke_icon!(
                "1.8",
                r#"<circle cx="6" cy="6" r="2.5"/><circle cx="6" cy="18" r="2.5"/><circle cx="18" cy="18" r="2.5"/><path d="M6 8.5v7M18 15.5V11a3 3 0 0 0-3-3h-4"/><path d="m13 5-2 3 2 3"/>"#
            ),
            Self::PullRequestDraft => stroke_icon!(
                "1.8",
                r##"<circle cx="6" cy="6" r="2.5"/><circle cx="6" cy="18" r="2.5"/><circle cx="18" cy="18" r="2.5"/><path d="M6 8.5v7M18 15.5V13"/><circle cx="18" cy="9" r="0.6" fill="#000"/><circle cx="18" cy="5" r="0.6" fill="#000"/>"##
            ),
            Self::Restore => stroke_icon!("2", r#"<path d="M7 17 17 7M9 7h8v8"/>"#),
            Self::Search => stroke_icon!(
                "1.8",
                r#"<circle cx="11" cy="11" r="7"/><path d="m20 20-3.5-3.5"/>"#
            ),
            Self::Settings => stroke_icon!(
                "1.8",
                r#"<path d="M10.63 4.63L10.93 1.86A10.2 10.2 0 0 1 13.07 1.86L13.37 4.63A7.5 7.5 0 0 1 16.25 5.82L18.42 4.07A10.2 10.2 0 0 1 19.93 5.58L18.18 7.75A7.5 7.5 0 0 1 19.37 10.63L22.14 10.93A10.2 10.2 0 0 1 22.14 13.07L19.37 13.37A7.5 7.5 0 0 1 18.18 16.25L19.93 18.42A10.2 10.2 0 0 1 18.42 19.93L16.25 18.18A7.5 7.5 0 0 1 13.37 19.37L13.07 22.14A10.2 10.2 0 0 1 10.93 22.14L10.63 19.37A7.5 7.5 0 0 1 7.75 18.18L5.58 19.93A10.2 10.2 0 0 1 4.07 18.42L5.82 16.25A7.5 7.5 0 0 1 4.63 13.37L1.86 13.07A10.2 10.2 0 0 1 1.86 10.93L4.63 10.63A7.5 7.5 0 0 1 5.82 7.75L4.07 5.58A10.2 10.2 0 0 1 5.58 4.07L7.75 5.82A7.5 7.5 0 0 1 10.63 4.63z"/><circle cx="12" cy="12" r="3"/>"#
            ),
            Self::Sidebar => stroke_icon!(
                "1.7",
                r#"<rect x="3" y="4" width="18" height="16" rx="3"/><path d="M9 4v16"/>"#
            ),
            Self::Tab => stroke_icon!(
                "1.8",
                r#"<rect x="3" y="5" width="18" height="14" rx="3"/><path d="M3 9h7V5"/>"#
            ),
            Self::Terminal => stroke_icon!(
                "1.8",
                r#"<rect x="3" y="4" width="18" height="16" rx="3"/><path d="m7 9 3 3-3 3M12 15h5"/>"#
            ),
            Self::User => stroke_icon!(
                "1.8",
                r#"<circle cx="12" cy="8" r="4"/><path d="M4 21c1.5-4 4.5-6 8-6s6.5 2 8 6"/>"#
            ),
        }
    }

    /// Brand marks keep their own color; everything else uses the given color.
    fn fixed_color(self) -> Option<Color> {
        match self {
            Self::ClaudeCode => Some(Color::Claude),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum IconSize {
    /// 11px
    XSmall,
    /// 12px
    Small,
    /// 14px
    #[default]
    Medium,
    /// 16px
    Large,
    Custom(Pixels),
}

impl IconSize {
    pub fn pixels(self) -> Pixels {
        match self {
            Self::XSmall => px(11.),
            Self::Small => px(12.),
            Self::Medium => px(14.),
            Self::Large => px(16.),
            Self::Custom(size) => size,
        }
    }
}

/// An icon. Decorative by default; call `accessible` when the icon carries
/// meaning that no nearby text gives.
#[derive(IntoElement)]
#[must_use]
pub struct Icon {
    name: IconName,
    size: IconSize,
    color: Color,
    degrees: f32,
    accessible: Option<(ElementId, SharedString)>,
}

impl Icon {
    pub fn new(name: IconName) -> Self {
        Self {
            name,
            size: IconSize::default(),
            color: Color::Default,
            degrees: 0.,
            accessible: None,
        }
    }

    pub fn size(mut self, size: IconSize) -> Self {
        self.size = size;
        self
    }

    pub fn color(mut self, color: Color) -> Self {
        self.color = color;
        self
    }

    /// Turns the icon around its center, clockwise, in degrees.
    pub fn rotate(mut self, degrees: f32) -> Self {
        self.degrees = degrees;
        self
    }

    /// Exposes the icon to VoiceOver as an image with this label.
    pub fn accessible(mut self, id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        self.accessible = Some((id.into(), label.into()));
        self
    }
}

impl RenderOnce for Icon {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let color = self.name.fixed_color().unwrap_or(self.color).hsla(cx);
        let size = self.size.pixels();
        let icon = svg()
            .data(self.name.svg().as_bytes())
            .size(size)
            .flex_none()
            .text_color(color)
            .when(self.degrees != 0., |icon| {
                icon.with_transformation(Transformation::rotate(radians(self.degrees.to_radians())))
            });

        match self.accessible {
            Some((id, label)) => div()
                .id(id)
                .role(Role::Image)
                .aria_label(label)
                .flex_none()
                .child(icon)
                .into_any_element(),
            None => icon.into_any_element(),
        }
    }
}

/// The terminal icon with a small honey lock on a cut-out: the mark of a terminal that
/// agents cannot use. A decoration: the row or tile that holds it says what it means.
#[derive(IntoElement)]
#[must_use]
pub struct LockedTerminalIcon {
    cutout: Option<Hsla>,
    debug_selector: Option<String>,
}

impl LockedTerminalIcon {
    pub fn new() -> Self {
        Self {
            cutout: None,
            debug_selector: None,
        }
    }

    /// Name for `VisualTestContext::debug_bounds`. Only recorded in test builds.
    pub fn debug_selector(mut self, selector: impl FnOnce() -> String) -> Self {
        self.debug_selector = Some(selector());
        self
    }

    /// The color of the surface behind the icon, which the lock's cut-out takes. Defaults to
    /// the panel color.
    pub fn cutout(mut self, color: Hsla) -> Self {
        self.cutout = Some(color);
        self
    }
}

impl Default for LockedTerminalIcon {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for LockedTerminalIcon {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let cutout = self.cutout.unwrap_or_else(|| cx.theme().colors().panel);

        div()
            .when_some(self.debug_selector, |icon, selector| {
                icon.debug_selector(move || selector)
            })
            .relative()
            .flex_none()
            .size(px(18.))
            .flex()
            .items_center()
            .justify_center()
            .child(
                Icon::new(IconName::Terminal)
                    .size(IconSize::Large)
                    .color(Color::Muted),
            )
            .child(
                div()
                    .absolute()
                    .right(px(-3.))
                    .bottom(px(-3.))
                    .size(px(11.))
                    .rounded_full()
                    .bg(cutout)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        Icon::new(IconName::Lock)
                            .size(IconSize::Custom(px(8.)))
                            .color(Color::Warn),
                    ),
            )
    }
}

impl Component for Icon {
    fn name() -> &'static str {
        "Icon"
    }

    fn preview(_window: &mut Window, _cx: &mut App) -> AnyElement {
        v_flex()
            .gap_6()
            .child(example_group(
                "All icons",
                IconName::ALL
                    .into_iter()
                    .map(|name| example(name.name(), Icon::new(name).size(IconSize::Large))),
            ))
            .child(example_group(
                "Sizes",
                [
                    ("11", IconSize::XSmall),
                    ("12", IconSize::Small),
                    ("14", IconSize::Medium),
                    ("16", IconSize::Large),
                ]
                .into_iter()
                .map(|(label, size)| example(label, Icon::new(IconName::Bee).size(size))),
            ))
            .child(example_group(
                "Colors",
                [
                    ("Default", Color::Default),
                    ("Muted", Color::Muted),
                    ("Faint", Color::Faint),
                    ("Accent", Color::Accent),
                    ("Ok", Color::Ok),
                    ("Warn", Color::Warn),
                ]
                .into_iter()
                .map(|(label, color)| {
                    example(
                        label,
                        Icon::new(IconName::Terminal)
                            .size(IconSize::Large)
                            .color(color),
                    )
                }),
            ))
            .child(example_group(
                "Agent kinds",
                [
                    example(
                        "Claude Code",
                        Icon::new(IconName::ClaudeCode)
                            .size(IconSize::Large)
                            .accessible("claude-code", "Claude Code"),
                    ),
                    example(
                        "Codex",
                        Icon::new(IconName::Codex)
                            .size(IconSize::Large)
                            .accessible("codex", "Codex"),
                    ),
                ],
            ))
            .child(example_group(
                "Locked terminal",
                [example("Mine", LockedTerminalIcon::new())],
            ))
            .into_any_element()
    }
}
