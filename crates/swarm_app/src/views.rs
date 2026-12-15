//! The main area: terminals, swarm and review views.

use std::any::Any;

use gpui::{
    AnyElement, App, AppContext as _, Bounds, Context, Div, DragMoveEvent, Entity, FocusHandle,
    MouseButton, Pixels, Role, SharedString, Size, Stateful, Subscription, Window, div, px,
};
use swarm_layout::{
    Activity, CELL, Cells, Layout, LayoutStyle, Rect, TileId, TileKind, TileSpec, cells_nearest,
    cells_up, content_rect,
};
use swarm_protocol::AgentRole;
use swarm_term_view::TerminalView;
use swarm_ui::fonts::MONO_FONT;
use swarm_ui::prelude::*;
use swarm_ui::{FocusStyle, Nudge, ResizeAxis, TILE_RADIUS, TextFieldSize, TileRing};

use crate::announce::announce;
use crate::daemon::{CHROME_HEIGHT, CHROME_WIDTH, exit_failed, has_ended, is_resumable};
use crate::model::{Agent, AgentKind, FakeLine, Terminal, TerminalId, TerminalKind};
use crate::sidebar::update_workspace;
use crate::swarm_view::resume_label;
use crate::tile_order::{NoGhost, TileMove, arranged};
use crate::workspace::{DataSource, View, Workspace};

/// The padding a terminal view leaves around its grid.
const VIEW_PADDING: f32 = 8.;
const CHAR_WIDTH: f32 = 7.2;
const ROW_HEIGHT: f32 = 17.;
/// The resize handle reaches this far above its parent's top, so its parent is this tall and
/// the handle ends at the tile's edge.
const HANDLE_HEIGHT: f32 = 4.;
/// The rows of the terminal a small tile shows.
const SMALL_TILE_ROWS: u16 = 12;
/// The rows of the terminal a process tile shows.
const PROCESS_TILE_ROWS: u16 = 8;
/// Cells an arrow key moves a resize, and with Shift.
const KEY_CELLS: u16 = 1;
const KEY_CELLS_LARGE: u16 = 5;
const FIRST_FRAME_AREA: Size<Pixels> = Size {
    width: px(1030.),
    height: px(790.),
};
/// The size a new user terminal starts with: about 650 × 470 px.
const DEFAULT_USER_SIZE: Cells = Cells::new(81, 59);

/// A drag on a user terminal's bottom edge.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Resizing {
    terminal: TerminalId,
}

/// The payload of a drag on a user terminal's resize handle.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ResizeDrag(TerminalId);

pub(crate) fn render(
    workspace: &Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    if workspace.has_no_projects() {
        return empty_state(workspace, cx).into_any_element();
    }

    if let Some(screen) = crate::cleanup::screen(workspace, window, cx) {
        return screen;
    }

    match workspace.view {
        View::Terminals => terminals(workspace, cx).into_any_element(),
        View::Swarm => crate::swarm_view::render(workspace, window, cx),
        View::Review => workspace
            .review
            .clone()
            .cached(crate::swarm_view::full_size())
            .into_any_element(),
    }
}

fn empty_state(workspace: &Workspace, cx: &mut Context<Workspace>) -> impl IntoElement + use<> {
    let live = workspace.source == DataSource::Live;

    v_flex()
        .id("empty-state")
        .role(Role::Group)
        .aria_label("No projects")
        .relative()
        .size_full()
        .items_center()
        .justify_center()
        .gap(px(12.))
        .when(crate::settings::easter_eggs(cx), |state| {
            state.child(honeycomb_behind(workspace))
        })
        .child(Label::new("No projects").color(Color::Faint))
        .child(
            Button::new("empty-add-project", "Add project")
                .track_focus(&workspace.add_project_focus)
                .debug_selector(|| "empty-add-project".to_owned())
                .icon(IconName::Plus)
                .disabled(!live)
                .on_click(cx.listener(|_, _, window, cx| Workspace::pick_project(window, cx))),
        )
}

/// The faint honeycomb of the empty states: it fills the parent and sits under its content.
fn honeycomb_behind(workspace: &Workspace) -> impl IntoElement + use<> {
    div()
        .debug_selector(|| "honeycomb".to_owned())
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .child(workspace.honeycomb.clone().cached(Honeycomb::cache_style()))
}

pub(crate) fn orchestrator_input(cx: &mut Context<Workspace>) -> (Entity<TextInput>, Subscription) {
    let input = cx.new(|cx| {
        let mut input = TextInput::new(cx);
        input.set_label("Message the orchestrator", cx);
        input.set_size(TextFieldSize::Large, cx);
        input.set_prefix(Some("\u{203a}".into()), cx);
        input.set_focus_style(FocusStyle::Border, cx);
        input.set_mono(true, cx);
        input
    });

    let subscription = cx.subscribe(&input, |workspace, _, event, cx| {
        if let TextInputEvent::Submitted(text) = event {
            workspace.submit_orchestrator(text, cx);
        }
    });

    (input, subscription)
}

fn to_rect(size: Size<Pixels>) -> Rect {
    Rect::new(0., 0., f32::from(size.width), f32::from(size.height))
}

/// Height of a tile that shows `rows` rows of the terminal font: the rows, the padding of
/// the terminal view and the tile's header and border.
fn rows_height(cell: Option<(f32, f32)>, rows: u16) -> f32 {
    let (_, cell_height) = cell.unwrap_or((CHAR_WIDTH, ROW_HEIGHT));

    f32::from(rows) * cell_height + 2. * VIEW_PADDING + CHROME_HEIGHT
}

/// The layout style with a small tile that shows [`SMALL_TILE_ROWS`] rows and a process
/// tile that shows [`PROCESS_TILE_ROWS`] rows of the default font, rounded up to whole
/// cells. A tile keeps its cells when the font size changes, and the terminal inside gets
/// fewer rows.
pub(crate) fn layout_style(workspace: &Workspace) -> LayoutStyle {
    LayoutStyle {
        small_tile_height: cells_up(rows_height(workspace.default_cell_size, SMALL_TILE_ROWS)),
        process_tile_height: cells_up(rows_height(workspace.default_cell_size, PROCESS_TILE_ROWS)),
        ..LayoutStyle::default()
    }
}

/// The columns and rows of the terminal in a tile of this size, with the measured size of
/// one cell: what the terminal view fits in the tile's body, and so what the daemon is told.
pub(crate) fn tile_grid(size: Size<Pixels>, cell: Option<(f32, f32)>) -> (u16, u16) {
    let (cell_width, cell_height) = cell.unwrap_or((CHAR_WIDTH, ROW_HEIGHT));
    let body = Size {
        width: size.width - px(CHROME_WIDTH),
        height: size.height - px(CHROME_HEIGHT),
    };
    let cell = Size {
        width: px(cell_width),
        height: px(cell_height),
    };
    let grid = TerminalView::grid_in(body, cell);

    (grid.cols, grid.rows)
}

fn activity_of(status: AgentStatus) -> Activity {
    match status {
        AgentStatus::Blocked | AgentStatus::Error => Activity::Attention,
        AgentStatus::Working => Activity::Working,
        AgentStatus::Done => Activity::Done,
        AgentStatus::Idle | AgentStatus::Unknown => Activity::Idle,
    }
}

/// A process that ended with a failure needs attention, so its tile grows.
fn process_activity(terminal: &Terminal) -> Activity {
    if terminal.exit.as_ref().is_some_and(exit_failed) {
        Activity::Attention
    } else {
        Activity::Running
    }
}

/// What a process terminal is doing: running, ended well, or ended with a failure.
pub(crate) fn process_status(terminal: &Terminal) -> AgentStatus {
    match &terminal.exit {
        None => AgentStatus::Working,
        Some(exit) if exit_failed(exit) => AgentStatus::Error,
        Some(_) => AgentStatus::Done,
    }
}

fn tile_kind(kind: TerminalKind) -> TileKind {
    match kind {
        TerminalKind::Orchestrator => TileKind::Orchestrator,
        TerminalKind::Worker => TileKind::Worker,
        TerminalKind::Process => TileKind::Process,
        TerminalKind::User => TileKind::User,
    }
}

fn tile_spec(
    workspace: &Workspace,
    terminal: &Terminal,
    activity: Activity,
    large: bool,
) -> TileSpec {
    let mut spec = TileSpec::new(TileId(terminal.id.0), tile_kind(terminal.kind), activity);
    spec.minimized = workspace.minimized.contains(&terminal.id);
    spec.large = large;

    if terminal.kind == TerminalKind::User {
        spec.fixed = workspace.user_sizes.get(&terminal.id).copied();
    }

    spec
}

/// The open task's tiles in layout order: orchestrator, workers, processes, user terminals.
/// A Start task has no workers: its grill agent or orchestrator, then the processes and
/// user terminals.
pub(crate) fn tile_specs(workspace: &Workspace) -> Vec<TileSpec> {
    let data = &workspace.data;
    let task = workspace.active_task();

    if task.is_start {
        let grill = task
            .grill
            .and_then(|id| data.agent(id))
            .filter(|agent| !has_ended(agent))
            .and_then(|agent| data.terminal(agent.terminal))
            .map(|terminal| tile_spec(workspace, terminal, Activity::Working, false));
        let orchestrator = task
            .orchestrator
            .filter(|_| grill.is_none())
            .and_then(|id| data.agent(id))
            .and_then(|agent| data.terminal(agent.terminal))
            .map(|terminal| tile_spec(workspace, terminal, Activity::Working, false));
        let others = task
            .processes
            .iter()
            .chain(&task.user_terminals)
            .filter_map(|id| data.terminal(*id))
            .map(|terminal| tile_spec(workspace, terminal, process_activity(terminal), false));

        return grill
            .into_iter()
            .chain(orchestrator)
            .chain(others)
            .collect();
    }

    let agents = task
        .orchestrator
        .into_iter()
        .chain(task.workers.iter().copied())
        .filter_map(|id| data.agent(id))
        .filter(|agent| task.orchestrator == Some(agent.id) || !has_ended(agent))
        .filter_map(|agent| {
            let terminal = data.terminal(agent.terminal)?;
            Some((terminal, activity_of(agent.status), agent.tile_large))
        });
    let others = task
        .processes
        .iter()
        .chain(&task.user_terminals)
        .filter_map(|id| data.terminal(*id))
        .map(|terminal| (terminal, process_activity(terminal), false));

    let specs = agents
        .chain(others)
        .map(|(terminal, activity, large)| tile_spec(workspace, terminal, activity, large))
        .collect();
    let stored = workspace
        .tile_order
        .get(&task.id)
        .map_or(&[][..], Vec::as_slice);

    arranged(stored, specs)
}

/// The area the tiles are laid out in: the terminal area, or a default before it is measured.
fn layout_area(workspace: &Workspace) -> Size<Pixels> {
    workspace.terminal_area_size().unwrap_or(FIRST_FRAME_AREA)
}

/// The content area of the terminal area in whole cells: what the tiles may use.
fn content_cells(workspace: &Workspace) -> Cells {
    let content = content_rect(to_rect(layout_area(workspace)), &layout_style(workspace));

    Cells::nearest(content.size)
}

/// The smallest a user terminal tile gets.
fn min_tile() -> Cells {
    LayoutStyle::default().min_tile
}

pub(crate) fn compute_layout(workspace: &Workspace) -> Layout {
    let area = layout_area(workspace);

    let specs = tile_specs(workspace);

    if workspace.active_task().is_start {
        let recent: Vec<TileId> = workspace
            .recent_focus
            .iter()
            .map(|terminal| TileId(terminal.0))
            .collect();

        return start_layout(&specs, &start_regions(workspace, &specs), &recent);
    }

    swarm_layout::layout(to_rect(area), &specs, &layout_style(workspace))
}

/// What fills the main area of a Start tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StartMain {
    /// The plan editor, until the Start orchestrator runs.
    Editor,
    /// The tile of the running Start orchestrator.
    Terminal,
    /// The tile of the grill agent on the left, the read-only plan editor on the right.
    Grill,
}

/// How wide the plan editor is beside the grill agent's tile.
const GRILL_EDITOR_WIDTH: f32 = 560.;

impl StartMain {
    /// The widest the column grows.
    fn max_width(self) -> f32 {
        match self {
            Self::Editor => 760.,
            Self::Terminal => 880.,
            Self::Grill => 1600.,
        }
    }

    /// The space between the area and the column, across and down.
    fn padding(self) -> (f32, f32) {
        match self {
            Self::Editor | Self::Grill => (24., 20.),
            Self::Terminal => (24., 28.),
        }
    }
}

/// Where a Start tab puts the main area and the terminals under it. The layout and the plan
/// editor both read it, so the editor never runs under the tiles.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StartRegions {
    /// The plan editor, or the tile of the Start orchestrator or grill agent.
    pub(crate) main: Rect,
    /// The plan editor beside the grill agent's tile. `None` in the other modes.
    pub(crate) editor: Option<Rect>,
    /// The tiles that fit in the band under the main area, left to right. Empty when no
    /// other tile is shown: the main area then takes the whole column.
    pub(crate) band: Vec<Rect>,
}

impl StartRegions {
    /// One centered column. `waiting` is the number of other tiles that want a place in the
    /// band. The band is as tall as a small tile, and a tile in it is never narrower than
    /// the layout's smallest tile. The tiles that do not fit are left out, and so is the
    /// whole band when the main area would get less than the smallest tile's height.
    pub(crate) fn new(
        area: Size<Pixels>,
        main: StartMain,
        waiting: usize,
        style: &LayoutStyle,
    ) -> Self {
        let (pad_x, pad_y) = main.padding();
        let (gap, small_height) = (cell_px(style.gap), cell_px(style.small_tile_height));
        let min_tile = style.min_tile.to_size();
        let width = (f32::from(area.width) - 2. * pad_x).clamp(0., main.max_width());
        let height = (f32::from(area.height) - 2. * pad_y).max(0.);
        let x = (f32::from(area.width) - width) / 2.;

        let shown = u16::try_from(waiting)
            .unwrap_or(u16::MAX)
            .min(slots_in(width, style));
        let band_top = pad_y + height - small_height;
        let main_height = band_top - gap - pad_y;
        let (main_rect, band) = if shown == 0 || main_height < min_tile.height {
            (Rect::new(x, pad_y, width, height), Vec::new())
        } else {
            let tile_width = (width - f32::from(shown - 1) * gap) / f32::from(shown);
            let band = (0..shown)
                .map(|index| {
                    let left = x + f32::from(index) * (tile_width + gap);

                    Rect::new(left, band_top, tile_width, small_height)
                })
                .collect();

            (Rect::new(x, pad_y, width, main_height), band)
        };

        if main != StartMain::Grill {
            return Self {
                main: main_rect,
                editor: None,
                band,
            };
        }

        let editor_width = GRILL_EDITOR_WIDTH.min((main_rect.size.width - gap) / 2.);
        let (left, top, full, tall) = (
            main_rect.origin.x,
            main_rect.origin.y,
            main_rect.size.width,
            main_rect.size.height,
        );

        Self {
            main: Rect::new(left, top, full - gap - editor_width, tall),
            editor: Some(Rect::new(
                left + full - editor_width,
                top,
                editor_width,
                tall,
            )),
            band,
        }
    }
}

/// Whole cells in pixels.
fn cell_px(cells: u16) -> f32 {
    Cells::new(cells, 0).to_size().width
}

/// How many tiles of the smallest width fit side by side in `width`.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the count is clamped to the range of u16"
)]
fn slots_in(width: f32, style: &LayoutStyle) -> u16 {
    let gap = cell_px(style.gap);
    let slots = ((width + gap) / (style.min_tile.to_size().width + gap)).floor();

    slots.clamp(0., f32::from(u16::MAX)) as u16
}

/// The regions of the open Start tab. The plan editor shows until the Start orchestrator
/// runs, beside the grill agent's tile while that runs. The tiles in the tray do not take
/// a place in the band.
pub(crate) fn start_regions(workspace: &Workspace, specs: &[TileSpec]) -> StartRegions {
    let area = workspace.terminal_area_size().unwrap_or(FIRST_FRAME_AREA);
    let project = workspace.active_task().project;
    let main = if workspace.data.start_runs(project) {
        StartMain::Terminal
    } else if workspace.data.grill_runs(project) {
        StartMain::Grill
    } else {
        StartMain::Editor
    };
    let waiting = specs
        .iter()
        .filter(|spec| spec.kind != TileKind::Orchestrator && !spec.minimized)
        .count();

    StartRegions::new(area, main, waiting, &layout_style(workspace))
}

/// The orchestrator's tile in the main area, and the other tiles in the band. A tile that
/// is minimized or does not fit in the band goes to the tray.
///
/// The band places user terminals before processes, and within a kind the tile that had the
/// focus last (`recent` lists them, the latest first). The tiles it places keep their order.
fn start_layout(specs: &[TileSpec], regions: &StartRegions, recent: &[TileId]) -> Layout {
    let mut wanting: Vec<&TileSpec> = specs
        .iter()
        .filter(|spec| spec.kind != TileKind::Orchestrator && !spec.minimized)
        .collect();
    // The sort is stable: tiles that never had the focus keep their order.
    wanting.sort_by_key(|spec| {
        (
            spec.kind != TileKind::User,
            recent
                .iter()
                .position(|id| *id == spec.id)
                .unwrap_or(usize::MAX),
        )
    });
    let in_band: Vec<TileId> = wanting
        .iter()
        .take(regions.band.len())
        .map(|spec| spec.id)
        .collect();

    let mut slots = regions.band.iter().copied();
    let mut layout = Layout::default();

    for spec in specs {
        let rect = match spec.kind {
            TileKind::Orchestrator => Some(regions.main),
            _ if in_band.contains(&spec.id) => slots.next(),
            _ => None,
        };

        match rect {
            Some(rect) => layout.placed.push((spec.id, rect)),
            None => layout.tray.push(spec.id),
        }
    }

    layout
}

impl Workspace {
    /// Applies a worker's `tile.grow` or `tile.shrink`. A tile the user minimized ignores it
    /// until the user restores the tile. Other agents and unknown ones change nothing.
    pub(crate) fn tile_requested(
        &mut self,
        agent: swarm_protocol::AgentId,
        large: bool,
        cx: &mut Context<Self>,
    ) {
        let minimized = &self.minimized;

        let Some(worker) = self.data.worker_with_daemon_id_mut(agent) else {
            return;
        };

        if minimized.contains(&worker.terminal) || worker.tile_large == large {
            return;
        }

        worker.tile_large = large;
        cx.notify();
    }

    pub(crate) fn stop_process(&mut self, terminal: TerminalId, cx: &mut Context<Self>) {
        self.close_process(terminal, cx);
    }

    /// Removes a process tile. A live process that still runs is killed.
    pub(crate) fn close_process(&mut self, terminal: TerminalId, cx: &mut Context<Self>) {
        let owner = self
            .data
            .tasks
            .iter()
            .find(|task| task.processes.contains(&terminal))
            .map(|task| task.id);
        let Some(task) = owner else {
            return;
        };

        if let Some(live) = self.live_terminals.remove(&terminal) {
            live.kill_if_running(cx);
            self.dismissed_terminals.insert(live.daemon_id());
        }

        self.data.stop_process(task, terminal);
        self.disconnected.remove(&terminal);
        self.terminal_focus.remove(&terminal);
        self.minimized.remove(&terminal);
        self.forget_recent_focus(terminal);
        if self.focused_terminal == Some(terminal) {
            self.focused_terminal = self.neighbor_tile(terminal);
        }

        cx.notify();
    }

    /// Removes the tile of a user or process terminal.
    pub(crate) fn close_tile(&mut self, terminal: TerminalId, cx: &mut Context<Self>) {
        self.close_user_terminal(terminal, cx);
        self.close_process(terminal, cx);
    }

    /// The size a new user terminal tile starts with: the default, at most the content area
    /// less room for the orchestrator column, at least the smallest tile.
    pub(crate) fn planned_user_size(&self) -> Cells {
        let style = LayoutStyle::default();
        let size = if self.terminal_area_size().is_some() {
            let content = content_cells(self);
            let column = style.min_orchestrator.width + style.gap;

            Cells::new(
                DEFAULT_USER_SIZE
                    .width
                    .min(content.width.saturating_sub(column)),
                DEFAULT_USER_SIZE.height.min(content.height),
            )
        } else {
            DEFAULT_USER_SIZE
        };

        Cells::new(
            size.width.max(style.min_tile.width),
            size.height.max(style.min_tile.height),
        )
    }

    /// The number of a user terminal among the user terminals of its task, from 1.
    pub(crate) fn user_terminal_number(&self, terminal: TerminalId) -> usize {
        self.data
            .tasks
            .iter()
            .find_map(|task| task.user_terminals.iter().position(|id| *id == terminal))
            .map_or(1, |position| position + 1)
    }

    /// The tile beside `terminal` in the layout: the one after it, else the one before it.
    /// Focus moves there when the tile goes away.
    pub(crate) fn neighbor_tile(&self, terminal: TerminalId) -> Option<TerminalId> {
        let placed = &self.layout.placed;
        let position = placed.iter().position(|(tile, _)| tile.0 == terminal.0)?;

        placed
            .get(position + 1)
            .or_else(|| {
                position
                    .checked_sub(1)
                    .and_then(|before| placed.get(before))
            })
            .map(|(tile, _)| TerminalId(tile.0))
    }

    /// Opens a real terminal once the app has reached a daemon, else a fake one.
    pub(crate) fn new_user_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_work() {
            log::debug!("no task is open, cannot open a terminal");
            return;
        }

        let task = self.active_task().id;

        if let Some(client) = self.daemon.clone() {
            if client.is_connected() {
                self.create_live_terminal(client, task, None, None, window, cx);
            } else {
                log::warn!("the daemon is disconnected, cannot open a terminal");
            }

            return;
        }

        if self.source != DataSource::Sample {
            log::warn!("the daemon is not connected, cannot open a terminal");
            return;
        }

        let terminal = self.data.add_user_terminal(task);
        self.user_sizes.insert(terminal, self.planned_user_size());
        self.focused_terminal = Some(terminal);
        self.note_recent_focus(terminal);

        cx.notify();
    }

    /// Closes the tile. A live terminal that still runs is killed.
    pub(crate) fn close_user_terminal(&mut self, terminal: TerminalId, cx: &mut Context<Self>) {
        let owner = self
            .data
            .tasks
            .iter()
            .find(|task| task.user_terminals.contains(&terminal))
            .map(|task| task.id);
        let Some(task) = owner else {
            return;
        };

        if let Some(live) = self.live_terminals.remove(&terminal) {
            live.kill_if_running(cx);
        }

        self.github_terminal_closed(terminal, cx);
        self.drop_close_terminal_dialog(terminal, cx);
        self.data.close_user_terminal(task, terminal);
        self.disconnected.remove(&terminal);
        self.terminal_focus.remove(&terminal);
        self.resize_focus.remove(&terminal);
        self.user_sizes.remove(&terminal);
        self.minimized.remove(&terminal);
        self.forget_recent_focus(terminal);
        if self.focused_terminal == Some(terminal) {
            self.focused_terminal = self.neighbor_tile(terminal);
        }

        cx.notify();
    }

    /// The biggest a user terminal tile grows: the content area.
    fn largest_user_tile(&self) -> Cells {
        content_cells(self)
    }

    pub(crate) fn resize_user_terminal(
        &mut self,
        terminal: TerminalId,
        size: Cells,
        cx: &mut Context<Self>,
    ) {
        let (largest, smallest) = (self.largest_user_tile(), min_tile());
        let size = Cells::new(
            size.width.min(largest.width).max(smallest.width),
            size.height.min(largest.height).max(smallest.height),
        );

        if self.user_sizes.get(&terminal) != Some(&size) {
            self.user_sizes.insert(terminal, size);
            cx.notify();
        }
    }

    pub(crate) fn submit_orchestrator(&mut self, text: &SharedString, cx: &mut Context<Self>) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }

        let orchestrator = self
            .active_task()
            .orchestrator
            .and_then(|id| self.data.agent(id))
            .map(|agent| agent.terminal);
        let terminal =
            orchestrator.and_then(|id| self.data.terminals.iter_mut().find(|entry| entry.id == id));

        if let Some(terminal) = terminal {
            terminal.lines.push(FakeLine {
                text: format!("› {text}").into(),
                color: Color::Default,
            });
        }

        self.orchestrator_input
            .update(cx, |input, cx| input.set_text("", cx));
        cx.notify();
    }

    fn set_terminal_area(
        &mut self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let resized = self.terminal_area_size() != Some(bounds.size);
        self.terminal_area = Some(bounds);
        self.terminal_area_had_panel = self.visible_panel().is_some();

        // A notify during prepaint can wait for the next input; this draws right away.
        if resized {
            cx.on_next_frame(window, |_, _, cx| cx.notify());
        }
    }

    /// The tile reaches from its top to the pointer, wherever the pointer is in the window.
    fn drag_resize(&mut self, event: &DragMoveEvent<ResizeDrag>, cx: &mut Context<Self>) {
        if event.event.pressed_button != Some(MouseButton::Left) {
            self.end_resize(cx);
            return;
        }

        let terminal = event.drag(cx).0;
        let Some(rect) = self.layout.rect(TileId(terminal.0)) else {
            return;
        };

        if self.resizing.map(|resizing| resizing.terminal) != Some(terminal) {
            self.resizing = Some(Resizing { terminal });
            cx.notify();
        }

        let height = event.event.position.y - event.bounds.top() - px(rect.origin.y);
        let size = Cells::new(
            cells_nearest(rect.size.width),
            cells_nearest(f32::from(height)),
        );
        self.resize_user_terminal(terminal, size, cx);
    }

    fn end_resize(&mut self, cx: &mut Context<Self>) {
        if self.resizing.take().is_some() {
            cx.notify();
        }
    }

    /// Up and Down change the height by a cell, and by five with Shift. Home and End go to
    /// the limits.
    fn nudge_resize(&mut self, terminal: TerminalId, nudge: Nudge, cx: &mut Context<Self>) {
        let Some(rect) = self.layout.rect(TileId(terminal.0)) else {
            return;
        };

        let height = cells_nearest(rect.size.height);
        let height = match nudge {
            Nudge::Left => height.saturating_sub(KEY_CELLS),
            Nudge::LeftLarge => height.saturating_sub(KEY_CELLS_LARGE),
            Nudge::Right => height.saturating_add(KEY_CELLS),
            Nudge::RightLarge => height.saturating_add(KEY_CELLS_LARGE),
            Nudge::Smallest => min_tile().height,
            Nudge::Largest => self.largest_user_tile().height,
        };

        let size = Cells::new(cells_nearest(rect.size.width), height);
        self.resize_user_terminal(terminal, size, cx);
    }

    /// Whether the content area shows the grid: while a tile is being resized or dragged.
    pub(crate) fn grid_visible(&self, cx: &App) -> bool {
        self.resizing.is_some() || self.dragged_tile(cx).is_some()
    }
}

fn terminals(workspace: &Workspace, cx: &mut Context<Workspace>) -> impl IntoElement + use<> {
    let area = cx.entity();
    let term = cx.theme().colors().term;
    let editor = workspace.shown_plan_editor().map(|editor| {
        let regions = start_regions(workspace, &tile_specs(workspace));
        let main = regions.editor.unwrap_or(regions.main);

        div()
            .absolute()
            .left(px(main.origin.x))
            .top(px(main.origin.y))
            .w(px(main.size.width))
            .h(px(main.size.height))
            .child(editor)
    });
    let on_terminal = workspace.active_task().is_start && editor.is_none();
    let tiles: Vec<AnyElement> = workspace
        .layout
        .placed
        .iter()
        .filter_map(|(id, rect)| tile(workspace, TerminalId(id.0), *rect, cx))
        .collect();

    div()
        .on_children_prepainted(move |bounds, window, cx| {
            if let Some(first) = bounds.first() {
                area.update(cx, |workspace, cx| {
                    workspace.set_terminal_area(*first, window, cx);
                });
            }
        })
        .id("terminals")
        .size_full()
        .relative()
        .when(on_terminal, |area| area.bg(term))
        .on_drag_move(
            cx.listener(|workspace, event: &DragMoveEvent<ResizeDrag>, _, cx| {
                workspace.drag_resize(event, cx);
            }),
        )
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|workspace, _, _, cx| workspace.end_resize(cx)),
        )
        .on_mouse_up_out(
            MouseButton::Left,
            cx.listener(|workspace, _, _, cx| workspace.end_resize(cx)),
        )
        // Fills the area so its bounds are the layout area.
        .child(div().absolute().size_full())
        .when(workspace.grid_visible(cx), |area| {
            area.child(dot_grid(workspace))
        })
        .when(on_terminal && crate::settings::easter_eggs(cx), |area| {
            area.child(honeycomb_behind(workspace))
        })
        .children(editor)
        .children(tiles)
        .child(announce(
            "tile-status",
            LiveRegion::status(
                ("tile-status", workspace.tile_status_serial),
                workspace.tile_status.clone(),
            ),
        ))
}

/// The grid dots over the content area, behind the tiles.
fn dot_grid(workspace: &Workspace) -> impl IntoElement + use<> {
    let content = content_rect(to_rect(layout_area(workspace)), &layout_style(workspace));

    div()
        .debug_selector(|| "tile-dot-grid".to_owned())
        .absolute()
        .left(px(content.origin.x))
        .top(px(content.origin.y))
        .w(px(content.size.width))
        .h(px(content.size.height))
        .child(DotGrid::new(CELL))
}

fn tile(
    workspace: &Workspace,
    id: TerminalId,
    rect: Rect,
    cx: &mut Context<Workspace>,
) -> Option<AnyElement> {
    let terminal = workspace.data.terminal(id)?;
    let size = Size {
        width: px(rect.size.width),
        height: px(rect.size.height),
    };

    let mut frame = match terminal.kind {
        TerminalKind::User => user_frame(workspace, terminal, cx),
        TerminalKind::Process if workspace.live_terminals.contains_key(&id) => {
            live_process_frame(workspace, terminal, cx)
        }
        _ => agent_frame(workspace, terminal, cx),
    };

    if workspace.is_movable(id) {
        let area = cx.weak_entity();
        frame = frame.on_header_drag(TileMove(id), move |drag, _, _, cx| {
            let dragged = drag.0;
            update_workspace(&area, cx, |workspace, cx| {
                workspace.start_tile_drag(dragged, cx);
            });

            cx.new(|_| NoGhost)
        });
    }

    let dragged = workspace.dragged_tile(cx);

    let resizing = workspace
        .resizing
        .filter(|resizing| resizing.terminal == id);
    // A Start tab keeps its terminals at the height of the band: a handle would fight it.
    let handle =
        (terminal.kind == TerminalKind::User && !workspace.active_task().is_start).then(|| {
            let label = format!(
                "Resize your terminal {}",
                workspace.user_terminal_number(id)
            );
            let range = (
                min_tile().to_size().height,
                workspace.largest_user_tile().to_size().height,
            );

            let focus = workspace.resize_focus.get(&id)?;

            Some(
                resize_handle(
                    id,
                    &label,
                    size.height,
                    range,
                    resizing.is_some(),
                    focus,
                    cx,
                )
                .into_any_element(),
            )
        });
    let handle = handle.flatten();
    let badge = resizing.map(|_| size_badge(size, workspace.cell_size, cx));

    Some(
        div()
            .id(("tile-slot", id.0))
            .debug_selector(move || format!("tile-slot-{}", id.0))
            .absolute()
            .left(px(rect.origin.x))
            .top(px(rect.origin.y))
            .w(size.width)
            .h(size.height)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |workspace, _, _, cx| workspace.focus_terminal(id, cx)),
            )
            .on_drop(cx.listener(move |workspace, drag: &TileMove, _, cx| {
                workspace.drop_tile_on(drag.0, id, cx);
            }))
            .can_drop(accepts_drop_on(id, cx))
            .when(dragged == Some(id), |slot| slot.opacity(0.5))
            .child(frame)
            .children(handle)
            .children(badge)
            .when(dragged.is_some(), |slot| slot.child(drop_outline(id, cx)))
            .into_any_element(),
    )
}

/// Whether a tile drag may drop on the tile of `target`. It reads the workspace at the drop,
/// so it never goes stale.
fn accepts_drop_on(
    target: TerminalId,
    cx: &Context<Workspace>,
) -> impl Fn(&dyn Any, &mut Window, &mut App) -> bool + 'static {
    let workspace = cx.weak_entity();

    move |value, _, cx| {
        value.downcast_ref::<TileMove>().is_some_and(|drag| {
            workspace
                .read_with(cx, |workspace, _| {
                    workspace.accepts_tile_drop(drag.0, target)
                })
                .unwrap_or(false)
        })
    }
}

/// The accent outline on a tile a dragged tile may drop on. It lies over the tile, so the
/// content does not move.
fn drop_outline(target: TerminalId, cx: &Context<Workspace>) -> Div {
    let accent = cx.theme().colors().accent;

    div()
        .debug_selector(move || format!("tile-drop-{}", target.0))
        .absolute()
        .inset_0()
        .rounded(TILE_RADIUS)
        .can_drop(accepts_drop_on(target, cx))
        .drag_over::<TileMove>(move |style, _, _, _| style.border_2().border_color(accent))
}

fn lines(terminal: &Terminal, cx: &Context<Workspace>) -> Vec<AnyElement> {
    let soft = cx.theme().colors().soft;

    terminal
        .lines
        .iter()
        .map(|line| {
            let text = if line.text.is_empty() {
                SharedString::from(" ")
            } else {
                line.text.clone()
            };
            let typed = text.starts_with('›');

            div()
                .whitespace_nowrap()
                .text_color(line.color.hsla(cx))
                .when(typed, |row| {
                    row.bg(soft)
                        .rounded(px(4.))
                        .px(px(6.))
                        .mx(px(-6.))
                        .my(px(4.))
                })
                .child(text)
                .into_any_element()
        })
        .collect()
}

fn agent_frame(
    workspace: &Workspace,
    terminal: &Terminal,
    cx: &mut Context<Workspace>,
) -> TileFrame {
    let id = terminal.id;
    let agent = workspace
        .data
        .agents
        .iter()
        .find(|agent| agent.terminal == id);
    let focused = workspace.focused_terminal == Some(id);
    let name = workspace.tile_name(id);

    let icon = match (terminal.kind, agent.map(|agent| agent.kind)) {
        (TerminalKind::Process, _) => IconName::Terminal,
        (_, Some(AgentKind::Codex)) => IconName::Codex,
        _ => IconName::ClaudeCode,
    };
    let meta = agent.map(Agent::meta).or_else(|| terminal.meta.clone());
    let live = workspace.live_terminals.get(&id);
    let is_live_agent = agent.is_some_and(|agent| agent.daemon.is_some());

    let mut frame = TileFrame::new(("tile", id.0), icon, name.clone())
        .debug_selector(move || format!("tile-{}", id.0))
        .focused(focused)
        .attention(agent.is_some_and(|agent| {
            matches!(agent.status, AgentStatus::Blocked | AgentStatus::Error)
        }));

    // A live view tracks its own focus handle.
    if terminal.kind != TerminalKind::Orchestrator
        && live.is_none()
        && let Some(handle) = workspace.terminal_focus.get(&id)
    {
        frame = frame.track_focus(handle);
    }

    if is_live_agent && let Some(agent) = agent {
        frame = frame.accessible_label(agent.accessible_label());
    }

    if terminal.kind == TerminalKind::Process {
        frame = frame.accessible_label(process_tile_label(terminal));
    }
    if let Some(meta) = meta {
        frame = frame.meta(meta);
    }
    if let Some(link) = terminal.link.clone() {
        frame = frame.action(
            Label::new(link)
                .mono()
                .size(LabelSize::XSmall)
                .color(Color::Accent),
        );
    }

    frame = match (terminal.kind, agent) {
        (TerminalKind::Orchestrator, Some(agent)) => frame.status_ring(agent.status),
        (_, Some(agent)) => frame.status(agent.status),
        (_, None) if terminal.link.is_none() => frame.status(process_status(terminal)),
        (_, None) => frame,
    };

    if terminal.kind != TerminalKind::Orchestrator {
        frame = frame.action(
            IconButton::new(
                ("minimize", id.0),
                IconName::Minimize,
                format!("Move {name} to tray"),
            )
            .debug_selector(move || format!("tile-minimize-{}", id.0))
            .on_click(cx.listener(move |workspace, _, _, cx| workspace.minimize(id, cx))),
        );
    }
    if terminal.kind == TerminalKind::Process {
        frame = frame.action(
            IconButton::new(("stop", id.0), IconName::Close, format!("Stop {name}"))
                .on_click(cx.listener(move |workspace, _, _, cx| workspace.stop_process(id, cx))),
        );
    }
    if let Some(agent) = agent
        && agent
            .daemon
            .as_ref()
            .is_some_and(|daemon| daemon.role == AgentRole::Grill)
    {
        let project = workspace.data.task(agent.task).map(|task| task.project);

        frame = frame.action(
            IconButton::new(("stop", id.0), IconName::Close, format!("Stop {name}"))
                .debug_selector(move || format!("tile-stop-{}", id.0))
                .on_click(cx.listener(move |workspace, _, _, cx| {
                    if let Some(project) = project {
                        workspace.stop_grill(project, cx);
                    }
                })),
        );
    }

    if let Some(live) = live {
        return frame.child(div().size_full().child(live.view.clone()));
    }

    if let Some(agent) = agent.filter(|agent| has_ended(agent)) {
        return frame.child(ended_placeholder(agent, cx));
    }

    frame = frame.children(lines(terminal, cx));

    if terminal.kind == TerminalKind::Orchestrator && !is_live_agent {
        frame = frame.footer(div().m(px(10.)).child(workspace.orchestrator_input.clone()));
    }

    frame
}

/// What an ended agent's tile shows in place of a terminal: its status, and Resume when
/// the daemon can start it again.
fn ended_placeholder(agent: &Agent, cx: &mut Context<Workspace>) -> AnyElement {
    let id = agent.id;
    let resumable = is_resumable(agent);
    let status = if resumable { "Resumable" } else { "Stopped" };

    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .gap(px(10.))
        .child(
            div()
                .debug_selector(|| "tile-ended-status".to_owned())
                .child(Label::new(status).color(Color::Muted)),
        )
        .when(resumable, |column| {
            column.child(
                Button::new(("tile-resume", id.0 as usize), "Resume")
                    .accessible_label(resume_label(&agent.name))
                    .debug_selector(|| "tile-resume".to_owned())
                    .on_click(cx.listener(move |workspace, _, _, cx| {
                        workspace.resume_agent(id, cx);
                    })),
            )
        })
        .into_any_element()
}

fn live_process_frame(
    workspace: &Workspace,
    terminal: &Terminal,
    cx: &mut Context<Workspace>,
) -> TileFrame {
    let id = terminal.id;
    let name = workspace.tile_name(id);

    let mut frame = TileFrame::new(("tile", id.0), IconName::Terminal, name.clone())
        .debug_selector(move || format!("tile-{}", id.0))
        .accessible_label(process_tile_label(terminal))
        .focused(workspace.focused_terminal == Some(id))
        .status(process_status(terminal));

    if let Some(meta) = terminal.meta.clone() {
        frame = frame.meta(meta);
    }

    frame = frame
        .action(
            IconButton::new(
                ("minimize", id.0),
                IconName::Minimize,
                format!("Move {name} to tray"),
            )
            .on_click(cx.listener(move |workspace, _, _, cx| workspace.minimize(id, cx))),
        )
        .action(
            IconButton::new(("stop", id.0), IconName::Close, format!("Stop {name}"))
                .on_click(cx.listener(move |workspace, _, _, cx| workspace.stop_process(id, cx))),
        );

    match workspace.live_terminals.get(&id) {
        Some(live) => frame.child(div().size_full().child(live.view.clone())),
        None => frame,
    }
}

/// What VoiceOver reads for the tile of a process terminal: its name and how it is doing.
fn process_tile_label(terminal: &Terminal) -> String {
    format!(
        "{} process terminal, {}",
        terminal.title,
        process_status(terminal).label().to_lowercase()
    )
}

/// What the mark on a user terminal's tile says, and what a screen reader starts with.
const MINE: &str = "Mine";

/// The pill after the name in the header of a user terminal's tile: "Mine".
fn mine_mark(id: TerminalId) -> Stateful<Div> {
    div()
        .id(("mine", id.0))
        .debug_selector(move || format!("tile-mine-{}", id.0))
        .role(Role::Group)
        .aria_label(format!("{MINE}, agents have no access"))
        .child(Tag::new(MINE))
}

/// What VoiceOver reads for the tile of a user terminal: its number among the user terminals
/// of the task, its name, and "disconnected" when the daemon connection is gone.
fn user_tile_label(workspace: &Workspace, terminal: &Terminal) -> String {
    let disconnected = if workspace.disconnected.contains(&terminal.id) {
        ", disconnected"
    } else {
        ""
    };

    format!(
        "Your terminal {}, {}{disconnected}",
        workspace.user_terminal_number(terminal.id),
        terminal.title
    )
}

fn user_frame(
    workspace: &Workspace,
    terminal: &Terminal,
    cx: &mut Context<Workspace>,
) -> TileFrame {
    let id = terminal.id;
    let focused = workspace.focused_terminal == Some(id);

    let mut frame = TileFrame::new(("tile", id.0), IconName::Terminal, workspace.tile_name(id))
        .locked(true)
        .debug_selector(move || format!("tile-{}", id.0))
        .accessible_label(user_tile_label(workspace, terminal))
        .ring(TileRing::Fg)
        .focused(focused)
        .name_suffix(mine_mark(id));

    let live = workspace.live_terminals.get(&id);

    // A live tile's focus handle belongs to its view, which tracks it itself.
    if live.is_none()
        && let Some(handle) = workspace.terminal_focus.get(&id)
    {
        frame = frame.track_focus(handle);
    }

    if workspace.disconnected.contains(&id) {
        frame = frame.action(
            Label::new("disconnected")
                .mono()
                .size(LabelSize::XSmall)
                .color(Color::Warn),
        );
    } else if let Some(path) = terminal.meta.clone() {
        frame = frame.action(
            Label::new(path)
                .mono()
                .size(LabelSize::XSmall)
                .color(Color::Faint),
        );
    }

    let frame = frame.action(
        IconButton::new(
            ("close", id.0),
            IconName::Close,
            format!("Close {}", terminal.title),
        )
        .debug_selector(move || format!("tile-close-terminal-{}", id.0))
        .on_click(cx.listener(move |workspace, _, window, cx| {
            workspace.request_close_terminal(id, window, cx);
        })),
    );

    match live {
        Some(live) => frame.child(div().size_full().child(live.view.clone())),
        None => frame.children(lines(terminal, cx)),
    }
}

/// The handle on the bottom edge of a user terminal's tile. It reads its height in pixels
/// between `range`, and the arrow keys change it.
fn resize_handle(
    id: TerminalId,
    label: &str,
    height: Pixels,
    range: (f32, f32),
    dragging: bool,
    focus: &FocusHandle,
    cx: &Context<Workspace>,
) -> Div {
    let handle = tile_resize_handle(id, label, height, range, dragging, focus, cx);

    div()
        .debug_selector(move || format!("resize-{}", id.0))
        .absolute()
        .left_0()
        .right_0()
        .bottom_0()
        .h(px(HANDLE_HEIGHT))
        .child(handle)
}

fn tile_resize_handle(
    id: TerminalId,
    label: &str,
    height: Pixels,
    range: (f32, f32),
    dragging: bool,
    focus: &FocusHandle,
    cx: &Context<Workspace>,
) -> ResizeHandle {
    let workspace = cx.weak_entity();

    ResizeHandle::new(("resize", id.0), label.to_owned(), focus)
        .axis(ResizeAxis::Vertical)
        .corner_radius(TILE_RADIUS)
        .value(f32::from(height), range.0, range.1)
        .dragging(dragging)
        .on_drag(ResizeDrag(id))
        .on_nudge(move |nudge, _, cx| {
            update_workspace(&workspace, cx, |workspace, cx| {
                workspace.nudge_resize(id, nudge, cx);
            });
        })
}

fn size_badge(size: Size<Pixels>, cell: Option<(f32, f32)>, cx: &Context<Workspace>) -> AnyElement {
    let colors = cx.theme().colors();
    let (columns, rows) = tile_grid(size, cell);

    div()
        .absolute()
        .right(px(12.))
        .bottom(px(12.))
        .px(px(8.))
        .py(px(2.))
        .rounded(px(5.))
        .bg(colors.accent)
        .text_color(colors.ground)
        .font_family(MONO_FONT)
        .text_size(px(11.))
        .child(format!("{columns}×{rows}"))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use gpui::{TestAppContext, VisualTestContext};
    use swarm_term::ExitStatus;

    use super::*;
    use crate::actions::{self, NewTerminal, PlanWithOrchestrator};

    /// Whole cells in pixels.
    fn px_of(cells: u16) -> f32 {
        f32::from(cells) * CELL
    }

    use crate::model::{AgentId, TaskId};

    /// The first terminal the app adds to the sample data.
    const USER_TERMINAL: u32 = 14;

    fn setup(cx: &mut TestAppContext) -> (Entity<Workspace>, &mut VisualTestContext) {
        cx.update(|cx| {
            swarm_ui::theme::init(cx);
            actions::bind_keys(cx);
        });

        let (workspace, cx) = cx.add_window_view(Workspace::with_sample);
        cx.run_until_parked();

        (workspace, cx)
    }

    fn terminal_of(workspace: &Workspace, agent: usize) -> TerminalId {
        let id = workspace.active_task().workers.get(agent).copied();
        let agent = workspace.data.agent(id.unwrap_or(AgentId(u32::MAX)));

        agent.map_or(TerminalId(u32::MAX), |agent| agent.terminal)
    }

    fn is_placed(workspace: &Workspace, terminal: TerminalId) -> bool {
        workspace.layout.rect(TileId(terminal.0)).is_some()
    }

    fn in_tray(workspace: &Workspace, terminal: TerminalId) -> bool {
        workspace.layout.tray.contains(&TileId(terminal.0))
    }

    fn redraw(cx: &mut VisualTestContext) {
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
    }

    #[test]
    fn blocked_agents_need_attention() {
        assert_eq!(activity_of(AgentStatus::Blocked), Activity::Attention);
    }

    #[test]
    fn working_agents_are_working() {
        assert_eq!(activity_of(AgentStatus::Working), Activity::Working);
    }

    #[test]
    fn done_and_idle_agents_map_to_their_own_activity() {
        assert_eq!(activity_of(AgentStatus::Done), Activity::Done);
        assert_eq!(activity_of(AgentStatus::Idle), Activity::Idle);
    }

    #[test]
    fn the_grid_of_a_tile_leaves_out_its_frame_and_the_padding_of_the_view() {
        let size = Size {
            width: px(648.),
            height: px(272.),
        };

        // (648 - 26 - 16) / 7.2 columns and (272 - 56 - 16) / 17 rows.
        assert_eq!(tile_grid(size, None), (84, 11));
    }

    #[test]
    fn a_bigger_cell_fits_fewer_cells_in_the_same_tile() {
        let size = Size {
            width: px(648.),
            height: px(272.),
        };

        assert_eq!(tile_grid(size, Some((9., 22.))), (67, 9));
    }

    #[gpui::test]
    fn the_size_badge_counts_the_grid_the_view_is_given(cx: &mut TestAppContext) {
        let (_, cx) = setup(cx);
        let tile = Size {
            width: px(651.),
            height: px(473.),
        };

        cx.update(|window, cx| {
            let cell = TerminalView::cell_size(15., window, cx);
            let body = Size {
                width: tile.width - px(CHROME_WIDTH),
                height: tile.height - px(CHROME_HEIGHT),
            };
            let given = TerminalView::size_for(body, 15., window, cx);

            let shown = tile_grid(tile, Some((f32::from(cell.width), f32::from(cell.height))));

            assert_eq!(shown, (given.cols, given.rows));
        });
    }

    #[test]
    fn a_small_tile_shows_twelve_rows_of_the_terminal_font() {
        assert!((rows_height(Some((7.2, 17.)), SMALL_TILE_ROWS) - 276.).abs() < 0.01);
        assert!((rows_height(Some((8., 20.)), SMALL_TILE_ROWS) - 312.).abs() < 0.01);
        assert!((rows_height(None, SMALL_TILE_ROWS) - 276.).abs() < 0.01);
    }

    #[gpui::test]
    fn the_layout_style_takes_the_small_tile_from_the_cell_of_the_default_font(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = setup(cx);

        let measured = workspace.read_with(cx, |workspace, _| {
            (
                workspace.default_cell_size,
                layout_style(workspace).small_tile_height,
            )
        });
        workspace.update(cx, |workspace, _| {
            workspace.default_cell_size = Some((9., 22.));
        });
        let larger =
            workspace.read_with(cx, |workspace, _| layout_style(workspace).small_tile_height);

        let (cell, height) = measured;
        assert_eq!(cell.map(|(_, height)| height), Some(17.));
        // 276 px is 34.5 cells, 336 px is 42.
        assert_eq!(height, 35);
        assert_eq!(larger, 42);
    }

    #[gpui::test]
    fn the_layout_style_ignores_the_cell_of_the_current_font(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let style = |workspace: &Workspace| {
            let style = layout_style(workspace);

            (style.small_tile_height, style.process_tile_height)
        };

        let before = workspace.read_with(cx, |workspace, _| style(workspace));
        workspace.update(cx, |workspace, _| workspace.cell_size = Some((9., 22.)));
        let after = workspace.read_with(cx, |workspace, _| style(workspace));

        assert_eq!(before, after);
    }

    #[gpui::test]
    fn a_process_tile_shows_eight_rows_of_the_terminal_font(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let height = workspace.read_with(cx, |workspace, _| {
            layout_style(workspace).process_tile_height
        });

        cx.update(|window, cx| {
            let body = Size {
                width: px(300.),
                height: px(px_of(height) - CHROME_HEIGHT),
            };
            let grid = TerminalView::size_for(body, 13., window, cx);

            assert_eq!(grid.rows, PROCESS_TILE_ROWS);
        });
    }

    fn rect_of(workspace: &Workspace, terminal: TerminalId) -> Rect {
        workspace
            .layout
            .rect(TileId(terminal.0))
            .unwrap_or_default()
    }

    #[gpui::test]
    fn the_orchestrator_takes_most_of_the_width_and_workers_are_small_boxes(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = setup(cx);
        redraw(cx);

        workspace.read_with(cx, |workspace, _| {
            let area = workspace
                .terminal_area_size()
                .expect("the area is measured");
            let style = layout_style(workspace);
            let content = content_rect(to_rect(area), &style).size;
            let small = px_of(style.small_tile_height);
            let orchestrator = workspace
                .active_task()
                .orchestrator
                .and_then(|id| workspace.data.agent(id))
                .map(|agent| rect_of(workspace, agent.terminal))
                .expect("the sample has an orchestrator");

            // 65 % of the content width, in whole cells rounded down.
            let share = (content.width / CELL * 0.65).floor() * CELL;
            assert!((orchestrator.size.width - share).abs() < f32::EPSILON);
            assert!((orchestrator.size.height - content.height).abs() < f32::EPSILON);

            let working = workspace
                .active_task()
                .workers
                .iter()
                .filter_map(|id| workspace.data.agent(*id))
                .find(|agent| agent.status == AgentStatus::Working)
                .map(|agent| rect_of(workspace, agent.terminal))
                .expect("the sample has a working worker");
            assert!((working.size.height - small).abs() < 0.5);
            assert!(working.origin.x >= orchestrator.right());
            assert!(working.size.height < f32::from(area.height) / 2.);
        });
    }

    #[gpui::test]
    fn a_blocked_worker_grows_and_shrinks_back_when_it_works_again(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let blocked = workspace.read_with(cx, |workspace, _| {
            workspace
                .data
                .agents
                .iter()
                .find(|agent| agent.status == AgentStatus::Blocked)
                .map(|agent| (agent.id, agent.terminal))
        });
        let (agent, terminal) = blocked.expect("the sample has a blocked worker");
        redraw(cx);
        let height = |cx: &mut VisualTestContext| {
            workspace.read_with(cx, |workspace, _| rect_of(workspace, terminal).size.height)
        };

        let grown = height(cx);
        workspace.update(cx, |workspace, cx| {
            if let Some(entry) = workspace
                .data
                .agents
                .iter_mut()
                .find(|entry| entry.id == agent)
            {
                entry.status = AgentStatus::Working;
            }
            cx.notify();
        });
        redraw(cx);
        let small = workspace.read_with(cx, |workspace, _| {
            px_of(layout_style(workspace).small_tile_height)
        });

        assert!(grown > small + 50.);
        assert!((height(cx) - small).abs() < 0.5);
    }

    #[gpui::test]
    fn a_tall_window_shows_the_tall_box_with_process_terminals_below_it(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        cx.simulate_resize(gpui::size(px(1600.), px(1300.)));
        redraw(cx);
        redraw(cx);

        workspace.read_with(cx, |workspace, _| {
            let blocked = workspace
                .data
                .agents
                .iter()
                .find(|agent| agent.status == AgentStatus::Blocked)
                .map(|agent| rect_of(workspace, agent.terminal))
                .expect("the sample has a blocked worker");
            let style = layout_style(workspace);
            let tall = px_of(2 * style.small_tile_height + style.gap);
            assert!((blocked.size.height - tall).abs() < 0.5);

            let below: Vec<Rect> = workspace
                .active_task()
                .processes
                .iter()
                .map(|id| rect_of(workspace, *id))
                .filter(|rect| rect.size.width > 0. && rect.origin.y >= blocked.bottom())
                .collect();
            assert!(!below.is_empty(), "no process terminal below {blocked:?}");
            assert!(
                below
                    .iter()
                    .all(|rect| (rect.origin.x - blocked.origin.x).abs() < 0.5)
            );
        });
    }

    #[gpui::test]
    fn specs_start_with_the_orchestrator_then_workers_then_processes(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);

        let kinds: Vec<TileKind> = workspace.read_with(cx, |workspace, _| {
            tile_specs(workspace).iter().map(|spec| spec.kind).collect()
        });

        assert_eq!(
            kinds,
            [
                TileKind::Orchestrator,
                TileKind::Worker,
                TileKind::Worker,
                TileKind::Worker,
                TileKind::Worker,
                TileKind::Process,
                TileKind::Process,
                TileKind::Process,
                TileKind::Process,
            ]
        );
    }

    fn process_activity_after_exit(exit: Option<ExitStatus>, cx: &mut TestAppContext) -> Activity {
        let (workspace, cx) = setup(cx);
        let process = workspace.update(cx, |workspace, _| {
            let process = workspace.active_task().processes.first().copied();
            let process = process.unwrap_or(TerminalId(u32::MAX));

            if let Some(exit) = exit {
                workspace.data.set_terminal_exit(process, exit);
            }

            process
        });

        workspace.read_with(cx, |workspace, _| {
            tile_specs(workspace)
                .iter()
                .find(|spec| spec.id == TileId(process.0))
                .map_or(Activity::Idle, |spec| spec.activity)
        })
    }

    #[gpui::test]
    fn a_process_that_failed_needs_attention(cx: &mut TestAppContext) {
        let failed = Some(ExitStatus::Code(2));
        let killed = Some(ExitStatus::Signal("SIGKILL".to_owned()));

        assert_eq!(process_activity_after_exit(failed, cx), Activity::Attention);
        assert_eq!(process_activity_after_exit(killed, cx), Activity::Attention);
    }

    #[gpui::test]
    fn a_process_that_runs_or_exited_well_stays_running(cx: &mut TestAppContext) {
        let well = Some(ExitStatus::Code(0));

        assert_eq!(process_activity_after_exit(None, cx), Activity::Running);
        assert_eq!(process_activity_after_exit(well, cx), Activity::Running);
    }

    #[gpui::test]
    fn the_terminal_area_is_measured(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);

        let area = workspace.read_with(cx, |workspace, _| workspace.terminal_area);

        assert!(area.is_some());
    }

    #[gpui::test]
    fn a_tab_switch_that_shows_the_panel_lays_out_for_the_new_area(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        cx.dispatch_action(PlanWithOrchestrator);
        redraw(cx);

        let before_measure = workspace.update(cx, |workspace, cx| {
            workspace.select_task(TaskId(1), cx);
            compute_layout(workspace)
        });
        redraw(cx);
        let measured = workspace.read_with(cx, |workspace, _| workspace.layout.clone());

        assert!(!measured.placed.is_empty());
        assert_eq!(before_measure.placed, measured.placed);
    }

    #[gpui::test]
    fn minimizing_a_worker_moves_it_to_the_tray(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let worker = workspace.read_with(cx, |workspace, _| terminal_of(workspace, 0));

        workspace.update(cx, |workspace, cx| workspace.minimize(worker, cx));
        redraw(cx);

        assert!(workspace.read_with(cx, |workspace, _| in_tray(workspace, worker)));
    }

    #[gpui::test]
    fn restoring_a_tray_chip_places_the_tile_again(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let worker = workspace.read_with(cx, |workspace, _| terminal_of(workspace, 0));
        workspace.update(cx, |workspace, cx| workspace.minimize(worker, cx));
        redraw(cx);

        workspace.update(cx, |workspace, cx| {
            workspace.restore(worker, cx);
            workspace.focus_terminal(worker, cx);
        });
        redraw(cx);

        assert!(workspace.read_with(cx, |workspace, _| is_placed(workspace, worker)));
    }

    fn end_agent(
        workspace: &Entity<Workspace>,
        id: AgentId,
        lifecycle: swarm_protocol::AgentLifecycle,
        cx: &mut VisualTestContext,
    ) {
        workspace.update(cx, |workspace, cx| {
            if let Some(agent) = workspace
                .data
                .agents
                .iter_mut()
                .find(|agent| agent.id == id)
            {
                agent.daemon = Some(crate::model::DaemonAgent {
                    id: swarm_protocol::AgentId(1),
                    project: swarm_protocol::ProjectId(1),
                    task: Some(swarm_protocol::TaskId(1)),
                    role: AgentRole::Worker,
                    terminal: None,
                    status: swarm_protocol::AgentStatus::Idle,
                    message: None,
                    lifecycle,
                    revision: 1,
                    worktree: std::path::PathBuf::new(),
                    branch: "swarm/x".into(),
                    story_writer: false,
                    busy: false,
                });
            }
            cx.notify();
        });
        redraw(cx);
    }

    #[gpui::test]
    fn a_resumable_or_stopped_worker_leaves_the_tile_layout_and_the_tray(cx: &mut TestAppContext) {
        use swarm_protocol::AgentLifecycle;

        let (workspace, cx) = setup(cx);
        let ids = workspace.read_with(cx, |workspace, _| workspace.active_task().workers.clone());
        let terminals: Vec<_> = (0..2)
            .map(|index| workspace.read_with(cx, |workspace, _| terminal_of(workspace, index)))
            .collect();
        assert!(workspace.read_with(cx, |workspace, _| {
            terminals
                .iter()
                .all(|terminal| is_placed(workspace, *terminal))
        }));

        end_agent(&workspace, ids[0], AgentLifecycle::Resumable, cx);
        end_agent(&workspace, ids[1], AgentLifecycle::Stopped, cx);

        let gone = workspace.read_with(cx, |workspace, _| {
            terminals
                .iter()
                .all(|terminal| !is_placed(workspace, *terminal) && !in_tray(workspace, *terminal))
        });
        assert!(gone);
    }

    #[gpui::test]
    fn a_resumable_orchestrator_tile_shows_its_status_and_resume(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let id = workspace.read_with(cx, |workspace, _| workspace.active_task().orchestrator);
        let id = id.unwrap_or(AgentId(u32::MAX));

        end_agent(
            &workspace,
            id,
            swarm_protocol::AgentLifecycle::Resumable,
            cx,
        );

        assert!(cx.debug_bounds("tile-ended-status").is_some());
        assert!(cx.debug_bounds("tile-resume").is_some());
    }

    #[gpui::test]
    fn a_stopped_orchestrator_tile_shows_its_status_without_resume(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let id = workspace.read_with(cx, |workspace, _| workspace.active_task().orchestrator);
        let id = id.unwrap_or(AgentId(u32::MAX));

        end_agent(&workspace, id, swarm_protocol::AgentLifecycle::Stopped, cx);

        assert!(cx.debug_bounds("tile-ended-status").is_some());
        assert!(cx.debug_bounds("tile-resume").is_none());
    }

    #[gpui::test]
    fn stopping_a_process_removes_its_tile(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let process = workspace.read_with(cx, |workspace, _| {
            workspace.active_task().processes.first().copied()
        });
        let process = process.unwrap_or(TerminalId(u32::MAX));

        workspace.update(cx, |workspace, cx| workspace.stop_process(process, cx));
        redraw(cx);

        let (placed, in_tray) = workspace.read_with(cx, |workspace, _| {
            (is_placed(workspace, process), in_tray(workspace, process))
        });
        assert!(!placed);
        assert!(!in_tray);
    }

    #[gpui::test]
    fn the_new_terminal_action_adds_a_placed_user_tile(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);

        cx.dispatch_action(NewTerminal);
        redraw(cx);

        let user = workspace.read_with(cx, |workspace, _| {
            workspace.active_task().user_terminals.first().copied()
        });
        let user = user.unwrap_or(TerminalId(u32::MAX));
        assert!(workspace.read_with(cx, |workspace, _| is_placed(workspace, user)));
    }

    #[gpui::test]
    fn resizing_a_user_terminal_changes_its_height(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        cx.dispatch_action(NewTerminal);
        redraw(cx);
        let user = workspace.read_with(cx, |workspace, _| {
            workspace.active_task().user_terminals.first().copied()
        });
        let user = user.unwrap_or(TerminalId(u32::MAX));

        workspace.update(cx, |workspace, cx| {
            workspace.resize_user_terminal(user, Cells::new(63, 38), cx);
        });
        redraw(cx);

        let height = workspace.read_with(cx, |workspace, _| {
            workspace
                .layout
                .rect(TileId(user.0))
                .map(|rect| rect.size.height)
        });
        assert_eq!(height, Some(px_of(38)));
    }

    #[gpui::test]
    fn submitting_the_orchestrator_input_appends_a_line(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let count = |workspace: &Workspace| {
            let id = workspace.active_task().orchestrator;
            let terminal = id
                .and_then(|id| workspace.data.agent(id))
                .map(|agent| agent.terminal);
            terminal
                .and_then(|id| workspace.data.terminal(id))
                .map(|terminal| terminal.lines.clone())
                .unwrap_or_default()
        };
        let before = workspace.read_with(cx, |workspace, _| count(workspace).len());

        workspace.update(cx, |workspace, cx| {
            workspace.submit_orchestrator(&"hello".into(), cx);
        });

        let lines = workspace.read_with(cx, |workspace, _| count(workspace));
        assert_eq!(lines.len(), before + 1);
        assert_eq!(lines.last().map(|line| line.text.as_ref()), Some("› hello"));
    }

    #[gpui::test]
    fn the_start_view_places_no_tile_while_the_plan_editor_shows(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);

        workspace.update(cx, |workspace, cx| {
            workspace.select_project(crate::model::ProjectId(3), cx);
        });
        redraw(cx);

        let (placed, tray) = workspace.read_with(cx, |workspace, _| {
            (workspace.layout.placed.len(), workspace.layout.tray.len())
        });
        assert_eq!(placed, 0);
        assert_eq!(tray, 0);
        assert!(cx.debug_bounds("plan-editor").is_some());
    }

    #[test]
    fn the_start_tile_is_centered_and_at_most_880_wide() {
        let area = Size {
            width: px(1200.),
            height: px(700.),
        };
        let spec = TileSpec::new(TileId(0), TileKind::Orchestrator, Activity::Working);
        let regions = StartRegions::new(area, StartMain::Terminal, 0, &LayoutStyle::default());

        let layout = start_layout(&[spec], &regions, &[]);

        let rect = layout.rect(TileId(0));
        assert_eq!(rect, Some(Rect::new(160., 28., 880., 644.)));
    }

    fn start_style() -> LayoutStyle {
        LayoutStyle {
            small_tile_height: cells_up(276.),
            ..LayoutStyle::default()
        }
    }

    fn start_gap() -> f32 {
        cell_px(start_style().gap)
    }

    fn area_of(width: f32, height: f32) -> Size<Pixels> {
        Size {
            width: px(width),
            height: px(height),
        }
    }

    fn orchestrator_spec() -> TileSpec {
        TileSpec::new(TileId(0), TileKind::Orchestrator, Activity::Working)
    }

    fn user_spec(id: u32) -> TileSpec {
        TileSpec::new(TileId(id), TileKind::User, Activity::Running)
    }

    #[test]
    fn without_other_tiles_the_editor_and_the_start_tile_keep_their_columns() {
        let area = area_of(1200., 700.);

        let editor = StartRegions::new(area, StartMain::Editor, 0, &start_style());
        let terminal = StartRegions::new(area, StartMain::Terminal, 0, &start_style());

        assert_eq!(editor.main, Rect::new(220., 20., 760., 660.));
        assert_eq!(terminal.main, Rect::new(160., 28., 880., 644.));
        assert!(editor.band.is_empty());
        assert!(terminal.band.is_empty());
    }

    #[test]
    fn the_band_takes_the_bottom_of_the_column_at_the_small_tile_height() {
        let regions =
            StartRegions::new(area_of(1200., 900.), StartMain::Terminal, 1, &start_style());

        let band = regions.band.first().copied().expect("one tile in the band");

        assert_eq!(band, Rect::new(160., 592., 880., 280.));
        assert_eq!(regions.main, Rect::new(160., 28., 880., 556.));
        assert!((regions.main.bottom() + start_gap() - band.origin.y).abs() < 0.01);
    }

    #[test]
    fn the_editor_column_gets_the_same_band() {
        let regions = StartRegions::new(area_of(1200., 900.), StartMain::Editor, 1, &start_style());

        let band = regions.band.first().copied().expect("one tile in the band");

        assert_eq!(band, Rect::new(220., 600., 760., 280.));
        assert_eq!(regions.main, Rect::new(220., 20., 760., 572.));
    }

    #[test]
    fn the_tiles_share_the_width_of_the_band_side_by_side() {
        let regions =
            StartRegions::new(area_of(1200., 900.), StartMain::Terminal, 2, &start_style());

        let lefts: Vec<f32> = regions.band.iter().map(|rect| rect.origin.x).collect();
        let widths: Vec<f32> = regions.band.iter().map(|rect| rect.size.width).collect();

        assert_eq!(lefts, [160., 604.]);
        assert_eq!(widths, [436., 436.]);
    }

    #[test]
    fn a_tile_in_the_band_is_never_narrower_than_the_smallest_tile() {
        let style = start_style();

        let regions = StartRegions::new(area_of(700., 900.), StartMain::Terminal, 5, &style);

        assert_eq!(regions.band.len(), 2);
        assert!(
            regions
                .band
                .iter()
                .all(|rect| rect.size.width >= style.min_tile.to_size().width)
        );
    }

    #[test]
    fn a_column_too_narrow_for_one_tile_has_no_band() {
        let regions =
            StartRegions::new(area_of(300., 900.), StartMain::Terminal, 2, &start_style());

        assert!(regions.band.is_empty());
        assert_eq!(regions.main, Rect::new(24., 28., 252., 844.));
    }

    #[test]
    fn a_short_area_sends_the_band_tiles_to_the_tray_and_keeps_the_main_area() {
        let regions =
            StartRegions::new(area_of(1200., 450.), StartMain::Terminal, 1, &start_style());
        let specs = [orchestrator_spec(), user_spec(1)];

        let layout = start_layout(&specs, &regions, &[]);

        assert!(regions.band.is_empty());
        assert_eq!(
            layout.rect(TileId(0)),
            Some(Rect::new(160., 28., 880., 394.))
        );
        assert_eq!(layout.tray, [TileId(1)]);
    }

    #[test]
    fn the_band_stays_while_the_main_area_keeps_the_height_of_the_smallest_tile() {
        let style = start_style();

        let regions = StartRegions::new(area_of(1200., 504.), StartMain::Terminal, 1, &style);

        assert_eq!(regions.band.len(), 1);
        assert!((regions.main.size.height - style.min_tile.to_size().height).abs() < f32::EPSILON);
    }

    #[test]
    fn the_band_goes_when_the_main_area_would_get_less_than_the_smallest_tile() {
        let regions =
            StartRegions::new(area_of(1200., 503.), StartMain::Terminal, 1, &start_style());

        assert!(regions.band.is_empty());
    }

    #[test]
    fn the_tiles_that_do_not_fit_in_the_band_go_to_the_tray() {
        let specs = [
            orchestrator_spec(),
            user_spec(1),
            user_spec(2),
            user_spec(3),
            user_spec(4),
            user_spec(5),
        ];
        let regions =
            StartRegions::new(area_of(700., 900.), StartMain::Terminal, 5, &start_style());

        let layout = start_layout(&specs, &regions, &[]);

        let placed: Vec<TileId> = layout.placed.iter().map(|(id, _)| *id).collect();
        assert_eq!(placed, [TileId(0), TileId(1), TileId(2)]);
        assert_eq!(layout.tray, [TileId(3), TileId(4), TileId(5)]);
    }

    #[test]
    fn a_minimized_tile_goes_to_the_tray_and_leaves_its_place_to_the_next() {
        let mut minimized = user_spec(1);
        minimized.minimized = true;
        let specs = [orchestrator_spec(), minimized, user_spec(2)];
        let regions =
            StartRegions::new(area_of(1200., 900.), StartMain::Terminal, 1, &start_style());

        let layout = start_layout(&specs, &regions, &[]);

        assert_eq!(layout.tray, [TileId(1)]);
        assert_eq!(layout.rect(TileId(2)), regions.band.first().copied());
        assert_eq!(layout.rect(TileId(0)), Some(regions.main));
    }

    fn process_spec(id: u32) -> TileSpec {
        TileSpec::new(TileId(id), TileKind::Process, Activity::Running)
    }

    #[test]
    fn a_user_terminal_beats_a_process_for_a_place_in_the_band() {
        let specs = [orchestrator_spec(), process_spec(1), user_spec(2)];
        let regions =
            StartRegions::new(area_of(560., 900.), StartMain::Terminal, 2, &start_style());

        let layout = start_layout(&specs, &regions, &[]);

        assert_eq!(regions.band.len(), 1);
        assert_eq!(layout.rect(TileId(2)), regions.band.first().copied());
        assert_eq!(layout.tray, [TileId(1)]);
    }

    #[test]
    fn the_user_terminal_that_had_the_focus_last_gets_a_place_in_the_band() {
        let specs = [
            orchestrator_spec(),
            user_spec(1),
            user_spec(2),
            user_spec(3),
        ];
        let regions =
            StartRegions::new(area_of(700., 900.), StartMain::Terminal, 3, &start_style());

        let layout = start_layout(&specs, &regions, &[TileId(3)]);

        assert_eq!(regions.band.len(), 2);
        assert_eq!(layout.tray, [TileId(2)]);
    }

    #[test]
    fn the_least_recent_user_terminal_goes_to_the_tray_first() {
        let specs = [
            orchestrator_spec(),
            user_spec(1),
            user_spec(2),
            user_spec(3),
        ];
        let regions =
            StartRegions::new(area_of(700., 900.), StartMain::Terminal, 3, &start_style());

        let layout = start_layout(&specs, &regions, &[TileId(2), TileId(3), TileId(1)]);

        assert_eq!(layout.tray, [TileId(1)]);
    }

    #[test]
    fn the_tiles_in_the_band_keep_their_order_when_the_focus_moves() {
        let specs = [orchestrator_spec(), user_spec(1), user_spec(2)];
        let regions =
            StartRegions::new(area_of(700., 900.), StartMain::Terminal, 2, &start_style());

        let layout = start_layout(&specs, &regions, &[TileId(2), TileId(1)]);

        assert_eq!(layout.rect(TileId(1)), regions.band.first().copied());
        assert_eq!(layout.rect(TileId(2)), regions.band.get(1).copied());
    }

    #[test]
    fn the_grill_splits_the_column_into_a_tile_and_the_plan_editor() {
        let area = area_of(1200., 700.);
        let gap = start_gap();

        let regions = StartRegions::new(area, StartMain::Grill, 0, &start_style());

        let editor = regions.editor.expect("the grill shows the editor");
        let (column, editor_width) = (1152., GRILL_EDITOR_WIDTH.min((1152. - gap) / 2.));
        assert_eq!(
            regions.main,
            Rect::new(24., 20., column - gap - editor_width, 660.)
        );
        assert_eq!(
            editor,
            Rect::new(24. + column - editor_width, 20., editor_width, 660.)
        );
        assert!((regions.main.size.height - editor.size.height).abs() < 0.01);
    }

    #[test]
    fn the_other_modes_have_no_editor_region() {
        let area = area_of(1200., 700.);

        let editor = StartRegions::new(area, StartMain::Editor, 0, &start_style());
        let terminal = StartRegions::new(area, StartMain::Terminal, 0, &start_style());

        assert_eq!(editor.editor, None);
        assert_eq!(terminal.editor, None);
    }

    #[test]
    fn in_a_narrow_column_the_grill_editor_is_at_most_half_the_column_minus_the_gap() {
        let gap = start_gap();

        let regions = StartRegions::new(area_of(700., 700.), StartMain::Grill, 0, &start_style());

        let editor = regions.editor.expect("the grill shows the editor");
        assert!((editor.size.width - (652. - gap) / 2.).abs() < 0.01);
        assert!(regions.main.right() + gap <= editor.origin.x + 0.01);
    }

    #[test]
    fn the_band_sits_under_both_parts_of_the_grill() {
        let regions = StartRegions::new(area_of(1200., 900.), StartMain::Grill, 1, &start_style());

        let band = regions.band.first().copied().expect("one tile in the band");
        let editor = regions.editor.expect("the grill shows the editor");

        assert!((band.size.width - 1152.).abs() < 0.01);
        assert!(band.origin.y >= regions.main.bottom());
        assert!(band.origin.y >= editor.bottom());
    }

    /// Opens a running grill agent on the project without tasks.
    fn run_grill(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) {
        workspace.update(cx, |workspace, cx| {
            let task = workspace.data.add_running_grill(crate::model::ProjectId(3));
            workspace.select_task(task, cx);
        });
        redraw(cx);
    }

    #[gpui::test]
    fn the_grill_tile_sits_in_the_main_region_beside_the_drawn_plan_editor(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = setup(cx);
        run_grill(&workspace, cx);

        let (tile, regions, terminal, origin) = workspace.read_with(cx, |workspace, _| {
            let regions = start_regions(workspace, &tile_specs(workspace));
            let terminal = workspace
                .active_task()
                .grill
                .and_then(|id| workspace.data.agent(id))
                .map_or(TerminalId(u32::MAX), |agent| agent.terminal);
            let area = workspace.terminal_area.expect("the area is measured");

            (
                workspace.layout.rect(TileId(terminal.0)),
                regions,
                terminal,
                (f32::from(area.origin.x), f32::from(area.origin.y)),
            )
        });

        let editor = bounds_rect("plan-editor", cx);
        let expected = regions.editor.expect("the grill shows the editor");
        assert_eq!(tile, Some(regions.main));
        assert!((editor.origin.x - origin.0 - expected.origin.x).abs() < 0.5);
        assert!((editor.size.width - expected.size.width).abs() < 0.5);
        assert_eq!(terminal, TerminalId(USER_TERMINAL));
        assert!(
            cx.debug_bounds("tile-stop-14").is_some(),
            "the tile has no stop button"
        );
    }

    #[gpui::test]
    fn a_user_terminal_under_the_grill_sits_under_the_tile_and_the_editor(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        run_grill(&workspace, cx);
        workspace.update_in(cx, Workspace::new_user_terminal);
        redraw(cx);
        let terminal = user_terminals(&workspace, cx)[0];

        let (tile, _) = on_screen(&workspace, terminal, cx);

        let editor = bounds_rect("plan-editor", cx);
        assert!(
            tile.origin.y >= editor.bottom(),
            "{tile:?} under {editor:?}"
        );
    }

    /// A user terminal on the Start tab of the project without tasks.
    fn start_with_terminals(
        count: usize,
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, &mut VisualTestContext) {
        let (workspace, cx) = setup(cx);

        workspace.update(cx, |workspace, cx| {
            workspace.select_project(crate::model::ProjectId(3), cx);
        });
        for _ in 0..count {
            cx.dispatch_action(NewTerminal);
        }
        redraw(cx);

        (workspace, cx)
    }

    fn user_terminals(workspace: &Entity<Workspace>, cx: &VisualTestContext) -> Vec<TerminalId> {
        workspace.read_with(cx, |workspace, _| {
            workspace.active_task().user_terminals.clone()
        })
    }

    /// The rect of a tile in window coordinates, and the terminal area it sits in.
    fn on_screen(
        workspace: &Entity<Workspace>,
        terminal: TerminalId,
        cx: &VisualTestContext,
    ) -> (Rect, Rect) {
        workspace.read_with(cx, |workspace, _| {
            let area = workspace.terminal_area.expect("the area is measured");
            let (x, y) = (f32::from(area.origin.x), f32::from(area.origin.y));
            let shift = |rect: Rect| {
                Rect::new(
                    rect.origin.x + x,
                    rect.origin.y + y,
                    rect.size.width,
                    rect.size.height,
                )
            };
            let tile = workspace
                .layout
                .rect(TileId(terminal.0))
                .expect("the tile is placed");
            let area = Rect::new(
                x,
                y,
                f32::from(area.size.width),
                f32::from(area.size.height),
            );

            (shift(tile), area)
        })
    }

    fn bounds_rect(selector: &'static str, cx: &mut VisualTestContext) -> Rect {
        let bounds = cx.debug_bounds(selector).expect("the element is on screen");

        Rect::new(
            f32::from(bounds.origin.x),
            f32::from(bounds.origin.y),
            f32::from(bounds.size.width),
            f32::from(bounds.size.height),
        )
    }

    #[gpui::test]
    fn a_user_terminal_on_the_start_tab_shows_under_the_plan_editor(cx: &mut TestAppContext) {
        let (workspace, cx) = start_with_terminals(1, cx);
        let terminal = user_terminals(&workspace, cx)[0];

        let (tile, area) = on_screen(&workspace, terminal, cx);

        let editor = bounds_rect("plan-editor", cx);
        assert!(tile.size.width > 0. && tile.size.height > 0.);
        assert!(
            tile.origin.y >= editor.bottom(),
            "{tile:?} under {editor:?}"
        );
        assert!(
            tile.bottom() <= area.bottom() + 0.01,
            "{tile:?} in {area:?}"
        );
        assert!(editor.size.height > 0.);
    }

    #[gpui::test]
    fn the_tile_of_a_user_terminal_on_the_start_tab_is_drawn(cx: &mut TestAppContext) {
        let (workspace, cx) = start_with_terminals(1, cx);
        let terminal = user_terminals(&workspace, cx)[0];

        assert_eq!(terminal, TerminalId(USER_TERMINAL));
        assert!(cx.debug_bounds("tile-slot-14").is_some());
    }

    /// Opens a running Start orchestrator on the project without tasks.
    fn run_start(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) {
        workspace.update(cx, |workspace, cx| {
            let task = workspace.data.add_running_start(crate::model::ProjectId(3));
            workspace.select_task(task, cx);
        });
    }

    #[gpui::test]
    fn a_user_terminal_under_a_running_start_orchestrator_does_not_overlap_it(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = setup(cx);
        run_start(&workspace, cx);
        workspace.update_in(cx, Workspace::new_user_terminal);
        redraw(cx);
        let terminal = user_terminals(&workspace, cx)[0];
        let orchestrator = workspace.read_with(cx, |workspace, _| {
            let id = workspace.active_task().orchestrator;
            id.and_then(|id| workspace.data.agent(id))
                .map_or(TerminalId(u32::MAX), |agent| agent.terminal)
        });

        let (tile, area) = on_screen(&workspace, terminal, cx);
        let (main, _) = on_screen(&workspace, orchestrator, cx);

        assert!(tile.size.width > 0. && tile.size.height > 0.);
        assert!(main.size.height > 0.);
        assert!(tile.origin.y >= main.bottom(), "{tile:?} under {main:?}");
        assert!(tile.bottom() <= area.bottom() + 0.01);
    }

    #[gpui::test]
    fn without_other_tiles_the_plan_editor_keeps_its_column(cx: &mut TestAppContext) {
        let (workspace, cx) = start_with_terminals(0, cx);

        let editor = bounds_rect("plan-editor", cx);

        let (width, height) = workspace.read_with(cx, |workspace, _| {
            let area = workspace
                .terminal_area_size()
                .expect("the area is measured");

            (f32::from(area.width), f32::from(area.height))
        });
        assert!((editor.size.width - (width - 48.).min(760.)).abs() < 0.5);
        assert!((editor.size.height - (height - 40.)).abs() < 0.5);
    }

    #[gpui::test]
    fn without_other_tiles_the_start_tile_keeps_its_column(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        run_start(&workspace, cx);
        redraw(cx);

        let (placed, width, height) = workspace.read_with(cx, |workspace, _| {
            let area = workspace
                .terminal_area_size()
                .expect("the area is measured");

            (
                workspace.layout.placed.clone(),
                f32::from(area.width),
                f32::from(area.height),
            )
        });

        assert_eq!(placed.len(), 1);
        let (_, rect) = placed[0];
        assert!((rect.size.width - (width - 48.).min(880.)).abs() < 0.5);
        assert!((rect.size.height - (height - 56.)).abs() < 0.5);
    }

    #[gpui::test]
    fn too_many_terminals_on_the_start_tab_go_to_the_tray(cx: &mut TestAppContext) {
        let (workspace, cx) = start_with_terminals(4, cx);

        let (placed, tray, capacity) = workspace.read_with(cx, |workspace, _| {
            let specs = tile_specs(workspace);

            (
                workspace.layout.placed.len(),
                workspace.layout.tray.len(),
                start_regions(workspace, &specs).band.len(),
            )
        });

        assert!(tray > 0, "all four terminals fit the band");
        assert_eq!(placed, capacity);
        assert_eq!(placed + tray, 4);
    }

    /// A Start tab with one terminal more than its band holds. Returns them, oldest first.
    fn start_over_capacity(
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, &mut VisualTestContext, Vec<TerminalId>) {
        let (workspace, cx) = start_with_terminals(0, cx);
        let capacity = workspace.read_with(cx, |workspace, _| {
            let area = workspace
                .terminal_area_size()
                .expect("the area is measured");
            let style = layout_style(workspace);

            StartRegions::new(area, StartMain::Editor, usize::MAX, &style)
                .band
                .len()
        });

        for _ in 0..=capacity {
            cx.dispatch_action(NewTerminal);
        }
        redraw(cx);
        let terminals = user_terminals(&workspace, cx);

        (workspace, cx, terminals)
    }

    fn places(
        workspace: &Entity<Workspace>,
        terminal: TerminalId,
        cx: &VisualTestContext,
    ) -> (bool, bool) {
        workspace.read_with(cx, |workspace, _| {
            (is_placed(workspace, terminal), in_tray(workspace, terminal))
        })
    }

    #[gpui::test]
    fn the_newest_terminal_on_the_start_tab_is_placed_and_the_oldest_goes_to_the_tray(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx, terminals) = start_over_capacity(cx);
        let (oldest, newest) = (terminals[0], terminals[terminals.len() - 1]);

        assert_eq!(places(&workspace, newest, cx), (true, false));
        assert_eq!(places(&workspace, oldest, cx), (false, true));
    }

    #[gpui::test]
    fn a_click_on_the_sidebar_row_of_a_tray_terminal_places_it_and_the_least_recent_leaves(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx, terminals) = start_over_capacity(cx);
        let (oldest, next) = (terminals[0], terminals[1]);
        let row = cx
            .debug_bounds("user-row-14")
            .expect("the row is on screen");

        assert_eq!(oldest, TerminalId(USER_TERMINAL));
        cx.simulate_click(
            row.origin + gpui::point(px(20.), px(14.)),
            gpui::Modifiers::none(),
        );
        redraw(cx);

        assert_eq!(places(&workspace, oldest, cx), (true, false));
        assert_eq!(places(&workspace, next, cx), (false, true));
    }

    #[gpui::test]
    fn picking_the_chip_of_a_tray_terminal_places_it_and_the_least_recent_leaves(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx, terminals) = start_over_capacity(cx);
        let (oldest, next) = (terminals[0], terminals[1]);

        workspace.update(cx, |workspace, cx| {
            workspace.restore(oldest, cx);
            workspace.focus_terminal(oldest, cx);
        });
        redraw(cx);

        assert_eq!(places(&workspace, oldest, cx), (true, false));
        assert_eq!(places(&workspace, next, cx), (false, true));
    }

    #[gpui::test]
    fn a_closed_terminal_leaves_the_list_of_the_terminals_that_had_the_focus(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx, terminals) = start_over_capacity(cx);
        let newest = terminals[terminals.len() - 1];

        workspace.update(cx, |workspace, cx| {
            workspace.close_user_terminal(newest, cx);
        });

        assert!(workspace.read_with(cx, |workspace, _| !workspace.recent_focus.contains(&newest)));
    }

    #[gpui::test]
    fn a_user_terminal_on_the_start_tab_keeps_the_band_height_and_has_no_resize_handle(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = start_with_terminals(1, cx);
        let terminal = user_terminals(&workspace, cx)[0];
        workspace.update(cx, |workspace, cx| {
            workspace.resize_user_terminal(terminal, Cells::new(63, 50), cx);
        });
        redraw(cx);

        let (height, small) = workspace.read_with(cx, |workspace, _| {
            let rect = workspace.layout.rect(TileId(terminal.0));

            (
                rect.map(|rect| rect.size.height),
                px_of(layout_style(workspace).small_tile_height),
            )
        });

        assert!((height.expect("the tile is placed") - small).abs() < 0.5);
        assert!(cx.debug_bounds("resize-14").is_none());
    }

    #[gpui::test]
    fn the_mine_mark_is_a_group_that_says_agents_have_no_access(cx: &mut TestAppContext) {
        use gpui::Element as _;
        use gpui::accesskit::{Node, Role as AccessRole};

        cx.update(swarm_ui::theme::init);

        let element = mine_mark(TerminalId(1)).into_element();
        let mut node = Node::new(AccessRole::Unknown);
        element.write_a11y_info(&mut node);

        assert_eq!(element.a11y_role(), Some(AccessRole::Group));
        assert_eq!(node.label(), Some("Mine, agents have no access"));
    }

    fn process_with_exit(exit: Option<ExitStatus>) -> Terminal {
        Terminal {
            id: TerminalId(1),
            kind: TerminalKind::Process,
            title: "cargo watch".into(),
            meta: None,
            owner: None,
            daemon_owner: None,
            link: None,
            exit,
            lines: Vec::new(),
        }
    }

    #[test]
    fn a_process_that_failed_is_in_error_and_one_that_ended_well_is_done() {
        let status = |exit| process_status(&process_with_exit(exit));

        assert_eq!(status(None), AgentStatus::Working);
        assert_eq!(status(Some(ExitStatus::Code(0))), AgentStatus::Done);
        assert_eq!(status(Some(ExitStatus::Code(101))), AgentStatus::Error);
        assert_eq!(
            status(Some(ExitStatus::Signal("SIGKILL".to_owned()))),
            AgentStatus::Error
        );
    }

    #[test]
    fn the_tile_of_a_failed_process_says_so() {
        let label = process_tile_label(&process_with_exit(Some(ExitStatus::Code(101))));

        assert_eq!(label, "cargo watch process terminal, error");
    }

    #[gpui::test]
    fn user_terminals_are_numbered_so_no_two_labels_match(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        cx.dispatch_action(NewTerminal);
        cx.dispatch_action(NewTerminal);
        redraw(cx);

        let labels = workspace.read_with(cx, |workspace, _| {
            workspace
                .active_task()
                .user_terminals
                .iter()
                .filter_map(|id| workspace.data.terminal(*id))
                .map(|terminal| user_tile_label(workspace, terminal))
                .collect::<Vec<_>>()
        });

        assert_eq!(labels, ["Your terminal 1, zsh", "Your terminal 2, zsh"]);
    }

    #[gpui::test]
    fn the_tile_of_a_disconnected_user_terminal_says_so(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        cx.dispatch_action(NewTerminal);
        redraw(cx);

        let label = workspace.update(cx, |workspace, _| {
            let id = *workspace
                .active_task()
                .user_terminals
                .last()
                .expect("a user terminal");
            workspace.disconnected.insert(id);
            let terminal = workspace.data.terminal(id).expect("the terminal");

            user_tile_label(workspace, terminal)
        });

        assert_eq!(label, "Your terminal 1, zsh, disconnected");
    }

    #[gpui::test]
    fn the_resize_handle_reads_its_height_and_names_its_terminal(cx: &mut TestAppContext) {
        use gpui::accesskit::{Node, Orientation as AccessOrientation, Role as AccessRole};
        use gpui::{Element as _, RenderOnce as _};

        let (workspace, cx) = setup(cx);

        let handle = workspace.update(cx, |_, cx| {
            tile_resize_handle(
                TerminalId(14),
                "Resize your terminal 2",
                px(300.),
                (160., 780.),
                false,
                &cx.focus_handle(),
                cx,
            )
        });
        let (role, node) = cx.update(|window, cx| {
            let element = handle.render(window, cx).into_element();
            let mut node = Node::new(AccessRole::Unknown);
            element.write_a11y_info(&mut node);

            (element.a11y_role(), node)
        });

        assert_eq!(role, Some(AccessRole::Splitter));
        assert_eq!(node.label(), Some("Resize your terminal 2"));
        assert_eq!(node.value(), Some("300 pixels"));
        assert_eq!(node.numeric_value(), Some(300.));
        assert_eq!(node.min_numeric_value(), Some(160.));
        assert_eq!(node.max_numeric_value(), Some(780.));
        assert_eq!(node.orientation(), Some(AccessOrientation::Horizontal));
    }

    /// A user terminal on the task, with its resize handle focused. Returns its height.
    fn focused_resize_handle(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> (TerminalId, f32) {
        cx.dispatch_action(NewTerminal);
        redraw(cx);

        let user = workspace.read_with(cx, |workspace, _| {
            workspace.active_task().user_terminals.first().copied()
        });
        let user = user.expect("a user terminal");
        let handle = workspace.read_with(cx, |workspace, _| workspace.resize_focus[&user].clone());
        cx.update(|window, cx| handle.focus(window, cx));

        (user, tile_height(workspace, user, cx))
    }

    #[gpui::test]
    fn closing_a_user_terminal_drops_its_resize_handle(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let (user, _) = focused_resize_handle(&workspace, cx);

        workspace.update(cx, |workspace, cx| workspace.close_user_terminal(user, cx));
        redraw(cx);

        let kept = workspace.read_with(cx, |workspace, _| {
            workspace.resize_focus.contains_key(&user)
        });
        assert!(!kept);
    }

    fn tile_height(
        workspace: &Entity<Workspace>,
        user: TerminalId,
        cx: &mut VisualTestContext,
    ) -> f32 {
        redraw(cx);

        workspace.read_with(cx, |workspace, _| {
            workspace
                .layout
                .rect(TileId(user.0))
                .map_or(0., |rect| rect.size.height)
        })
    }

    #[gpui::test]
    fn the_arrows_home_and_end_resize_a_user_terminal_from_its_handle(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let (user, start) = focused_resize_handle(&workspace, cx);

        cx.simulate_keystrokes("down");
        let after_down = tile_height(&workspace, user, cx);
        cx.simulate_keystrokes("up up");
        let after_up = tile_height(&workspace, user, cx);
        cx.simulate_keystrokes("home");
        let smallest = tile_height(&workspace, user, cx);

        assert!((after_down - (start + CELL)).abs() < f32::EPSILON);
        assert!((after_up - (start - CELL)).abs() < f32::EPSILON);
        assert!((smallest - min_tile().to_size().height).abs() < f32::EPSILON);
    }

    #[gpui::test]
    fn dragging_the_handle_sets_the_height_from_the_tile_top(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let (user, _) = focused_resize_handle(&workspace, cx);
        let handle = cx.debug_bounds("resize-14").expect("the handle");
        let area = cx.debug_bounds("tile-slot-14").expect("the tile");

        cx.simulate_mouse_down(handle.center(), MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_move(
            gpui::point(handle.center().x, area.top() + px(300.)),
            MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.simulate_mouse_move(
            gpui::point(handle.center().x, area.top() + px(320.)),
            MouseButton::Left,
            gpui::Modifiers::none(),
        );
        let dragged = tile_height(&workspace, user, cx);
        cx.simulate_mouse_up(
            gpui::point(handle.center().x, area.top() + px(320.)),
            MouseButton::Left,
            gpui::Modifiers::none(),
        );

        assert!((dragged - 320.).abs() < 0.5);
    }

    fn drag_to(cx: &mut VisualTestContext, x: Pixels, y: Pixels) {
        cx.simulate_mouse_move(
            gpui::point(x, y),
            MouseButton::Left,
            gpui::Modifiers::none(),
        );
    }

    #[gpui::test]
    fn a_resize_by_pointer_lands_on_the_nearest_whole_cell(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let (user, _) = focused_resize_handle(&workspace, cx);
        let handle = cx.debug_bounds("resize-14").expect("the handle");
        let slot = cx.debug_bounds("tile-slot-14").expect("the tile");
        let x = handle.center().x;

        cx.simulate_mouse_down(handle.center(), MouseButton::Left, gpui::Modifiers::none());
        // The first move starts the drag.
        drag_to(cx, x, slot.top() + px(300.));
        // 301 px is 37.6 cells; 299 px is 37.4 cells.
        drag_to(cx, x, slot.top() + px(301.));
        let above = tile_height(&workspace, user, cx);
        drag_to(cx, x, slot.top() + px(299.));
        let below = tile_height(&workspace, user, cx);
        cx.simulate_mouse_up(
            gpui::point(x, slot.top() + px(299.)),
            MouseButton::Left,
            gpui::Modifiers::none(),
        );

        assert!((above - px_of(38)).abs() < f32::EPSILON, "{above}");
        assert!((below - px_of(37)).abs() < f32::EPSILON, "{below}");
    }

    #[gpui::test]
    fn the_arrows_step_one_cell_and_shift_steps_five(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let (user, start) = focused_resize_handle(&workspace, cx);

        cx.simulate_keystrokes("shift-down");
        let larger = tile_height(&workspace, user, cx);
        cx.simulate_keystrokes("shift-up shift-up");
        let smaller = tile_height(&workspace, user, cx);
        cx.simulate_keystrokes("up");
        let one_up = tile_height(&workspace, user, cx);

        assert!((larger - (start + 5. * CELL)).abs() < f32::EPSILON);
        assert!((smaller - (start - 5. * CELL)).abs() < f32::EPSILON);
        assert!((one_up - (start - 6. * CELL)).abs() < f32::EPSILON);
    }

    #[gpui::test]
    fn the_dot_grid_shows_only_while_a_resize_runs(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let (user, _) = focused_resize_handle(&workspace, cx);
        let handle = cx.debug_bounds("resize-14").expect("the handle");
        let slot = cx.debug_bounds("tile-slot-14").expect("the tile");
        let x = handle.center().x;
        assert!(cx.debug_bounds("tile-dot-grid").is_none());

        cx.simulate_mouse_down(handle.center(), MouseButton::Left, gpui::Modifiers::none());
        drag_to(cx, x, slot.top() + px(300.));
        drag_to(cx, x, slot.top() + px(320.));
        tile_height(&workspace, user, cx);
        let during = cx.debug_bounds("tile-dot-grid");
        cx.simulate_mouse_up(
            gpui::point(x, slot.top() + px(320.)),
            MouseButton::Left,
            gpui::Modifiers::none(),
        );
        tile_height(&workspace, user, cx);
        let after = cx.debug_bounds("tile-dot-grid");

        let content = workspace.read_with(cx, |workspace, _| {
            content_rect(to_rect(layout_area(workspace)), &layout_style(workspace))
        });
        let during = during.expect("the dot grid shows during the drag");
        assert!((f32::from(during.size.width) - content.size.width).abs() < 0.5);
        assert!((f32::from(during.size.height) - content.size.height).abs() < 0.5);
        assert!(after.is_none());
    }

    #[gpui::test]
    fn a_user_terminal_tile_shows_the_mine_mark(cx: &mut TestAppContext) {
        let (_, cx) = setup(cx);
        cx.dispatch_action(NewTerminal);
        redraw(cx);

        assert!(cx.debug_bounds("tile-mine-14").is_some());
    }

    #[gpui::test]
    fn the_user_terminal_header_has_a_lock_badge_and_the_pill_after_the_name(
        cx: &mut TestAppContext,
    ) {
        let (_, cx) = setup(cx);
        cx.dispatch_action(NewTerminal);
        redraw(cx);

        let lock = cx.debug_bounds("tile-14-lock");
        let pill = cx.debug_bounds("tile-mine-14");

        assert!(lock.is_some());
        assert!(
            lock.zip(pill)
                .is_some_and(|(lock, pill)| lock.right() < pill.left())
        );
    }

    #[gpui::test]
    fn a_user_terminal_on_a_task_keeps_its_resize_handle(cx: &mut TestAppContext) {
        let (_, cx) = setup(cx);
        cx.dispatch_action(NewTerminal);
        redraw(cx);

        assert!(cx.debug_bounds("resize-14").is_some());
    }

    mod tile_requests {
        use std::path::PathBuf;

        use swarm_protocol::{
            AgentId as DaemonAgentId, AgentInfo, AgentRole, AgentStatus as DaemonStatus, Client,
            Event, Request, TerminalId as DaemonTerminalId, TerminalInfo,
            TerminalKind as DaemonKind,
        };
        use swarm_term::BlockedKind;

        use super::*;
        use crate::daemon::tests::{
            agent_info, fake_daemon_replying, info, real_task_workspace, wait_until,
        };

        const ORCHESTRATOR: u64 = 1;
        const API: u64 = 2;
        const UI: u64 = 3;
        /// The terminal a test attaches to make the fake daemon send request number 0.
        const FIRST_TRIGGER: u64 = 100;

        #[derive(Debug, PartialEq)]
        enum Height {
            Small,
            Tall,
            Process,
            Other(f32),
        }

        struct Rig {
            workspace: Entity<Workspace>,
            client: Client,
        }

        fn worker_info(id: u64, name: &str, status: DaemonStatus) -> AgentInfo {
            AgentInfo {
                role: AgentRole::Worker,
                name: name.into(),
                ..agent_info(id, 7, status)
            }
        }

        /// A daemon that sends `requests[n]` as a `TileRequest` when the client attaches
        /// terminal `FIRST_TRIGGER + n`.
        fn fake_daemon_requesting(requests: Vec<(u64, bool)>) -> PathBuf {
            fake_daemon_replying(move |request| match request {
                Request::Attach { id, .. } => {
                    id.0.checked_sub(FIRST_TRIGGER)
                        .and_then(|number| usize::try_from(number).ok())
                        .and_then(|number| requests.get(number))
                        .map(|&(agent, large)| Event::TileRequest {
                            agent: DaemonAgentId(agent),
                            large,
                        })
                }
                _ => None,
            })
        }

        /// Makes the fake daemon send request number `number`.
        fn send_request(rig: &Rig, number: u64) {
            let channels = rig
                .client
                .attach(DaemonTerminalId(FIRST_TRIGGER + number), 0)
                .expect("send the attach");

            drop(channels);
        }

        /// The task "login" with its orchestrator and two working workers, in a tall window.
        fn rig(
            requests: Vec<(u64, bool)>,
            cx: &mut TestAppContext,
        ) -> (Rig, &mut VisualTestContext) {
            let socket = fake_daemon_requesting(requests);
            let (workspace, cx, client) = real_task_workspace(&socket, cx);
            let agents = [
                agent_info(ORCHESTRATOR, 7, DaemonStatus::Working),
                worker_info(API, "api", DaemonStatus::Working),
                worker_info(UI, "ui", DaemonStatus::Working),
            ];
            for agent in &agents {
                change_agent(&workspace, agent, cx);
            }

            cx.simulate_resize(gpui::size(px(1600.), px(1300.)));
            redraw(cx);
            redraw(cx);

            (Rig { workspace, client }, cx)
        }

        fn change_agent(
            workspace: &Entity<Workspace>,
            agent: &AgentInfo,
            cx: &mut VisualTestContext,
        ) {
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.agent_changed(agent, Some(window), cx);
            });
        }

        fn terminal_of(workspace: &Workspace, agent: u64) -> TerminalId {
            workspace
                .data
                .agent_with_daemon_id(DaemonAgentId(agent))
                .map_or(TerminalId(u32::MAX), |agent| agent.terminal)
        }

        fn ask(rig: &Rig, agent: u64, large: bool, cx: &mut VisualTestContext) {
            rig.workspace.update(cx, |workspace, cx| {
                workspace.tile_requested(DaemonAgentId(agent), large, cx);
            });
        }

        fn height_of(
            rig: &Rig,
            terminal: impl Fn(&Workspace) -> TerminalId,
            cx: &mut VisualTestContext,
        ) -> Height {
            redraw(cx);

            rig.workspace.read_with(cx, |workspace, _| {
                let style = layout_style(workspace);
                let height = rect_of(workspace, terminal(workspace)).size.height;
                let tall = px_of(2 * style.small_tile_height + style.gap);
                let is = |expected: f32| (height - expected).abs() < 0.5;

                if is(px_of(style.small_tile_height)) {
                    Height::Small
                } else if is(tall) {
                    Height::Tall
                } else if is(px_of(style.process_tile_height)) {
                    Height::Process
                } else {
                    Height::Other(height)
                }
            })
        }

        fn tile(rig: &Rig, agent: u64, cx: &mut VisualTestContext) -> Height {
            height_of(rig, |workspace| terminal_of(workspace, agent), cx)
        }

        fn asked_large(rig: &Rig, agent: u64, cx: &VisualTestContext) -> bool {
            rig.workspace.read_with(cx, |workspace, _| {
                workspace
                    .data
                    .agent_with_daemon_id(DaemonAgentId(agent))
                    .is_some_and(|agent| agent.tile_large)
            })
        }

        fn nobody_asked(rig: &Rig, cx: &VisualTestContext) -> bool {
            rig.workspace.read_with(cx, |workspace, _| {
                workspace.data.agents.iter().all(|agent| !agent.tile_large)
            })
        }

        fn minimize(rig: &Rig, agent: u64, cx: &mut VisualTestContext) {
            rig.workspace.update(cx, |workspace, cx| {
                let terminal = terminal_of(workspace, agent);
                workspace.minimize(terminal, cx);
            });
        }

        fn restore(rig: &Rig, agent: u64, cx: &mut VisualTestContext) {
            rig.workspace.update(cx, |workspace, cx| {
                let terminal = terminal_of(workspace, agent);
                workspace.restore(terminal, cx);
            });
        }

        fn orchestrator_rect(rig: &Rig, cx: &mut VisualTestContext) -> Rect {
            redraw(cx);

            rig.workspace.read_with(cx, |workspace, _| {
                rect_of(workspace, terminal_of(workspace, ORCHESTRATOR))
            })
        }

        #[gpui::test]
        fn a_grow_request_makes_the_worker_tile_large_and_a_shrink_makes_it_small_again(
            cx: &mut TestAppContext,
        ) {
            let (rig, cx) = rig(Vec::new(), cx);
            assert_eq!(tile(&rig, API, cx), Height::Small);

            ask(&rig, API, true, cx);
            let grown = (tile(&rig, API, cx), tile(&rig, UI, cx));
            ask(&rig, API, false, cx);
            let shrunk = tile(&rig, API, cx);

            assert_eq!(grown, (Height::Tall, Height::Small));
            assert_eq!(shrunk, Height::Small);
        }

        #[gpui::test]
        fn a_blocked_worker_stays_large_after_a_shrink(cx: &mut TestAppContext) {
            let (rig, cx) = rig(Vec::new(), cx);
            let blocked = DaemonStatus::Blocked(BlockedKind::Permission);
            change_agent(&rig.workspace, &worker_info(API, "api", blocked), cx);

            let alone = tile(&rig, API, cx);
            ask(&rig, API, false, cx);
            let shrunk = tile(&rig, API, cx);
            change_agent(
                &rig.workspace,
                &worker_info(API, "api", DaemonStatus::Working),
                cx,
            );
            let working = tile(&rig, API, cx);

            assert_eq!(alone, Height::Tall);
            assert_eq!(shrunk, Height::Tall);
            assert_eq!(working, Height::Small);
        }

        #[gpui::test]
        fn a_minimized_worker_ignores_a_grow_until_the_user_restores_it(cx: &mut TestAppContext) {
            let (rig, cx) = rig(Vec::new(), cx);
            minimize(&rig, API, cx);

            ask(&rig, API, true, cx);
            restore(&rig, API, cx);
            let ignored = tile(&rig, API, cx);
            ask(&rig, API, true, cx);
            let heeded = tile(&rig, API, cx);

            assert_eq!(ignored, Height::Small);
            assert_eq!(heeded, Height::Tall);
        }

        #[gpui::test]
        fn a_minimized_worker_ignores_a_shrink_until_the_user_restores_it(cx: &mut TestAppContext) {
            let (rig, cx) = rig(Vec::new(), cx);
            ask(&rig, API, true, cx);
            minimize(&rig, API, cx);

            ask(&rig, API, false, cx);
            restore(&rig, API, cx);
            let ignored = tile(&rig, API, cx);
            ask(&rig, API, false, cx);
            let heeded = tile(&rig, API, cx);

            assert_eq!(ignored, Height::Tall);
            assert_eq!(heeded, Height::Small);
        }

        #[gpui::test]
        fn a_request_for_an_unknown_agent_changes_nothing(cx: &mut TestAppContext) {
            let (rig, cx) = rig(Vec::new(), cx);
            let before = (tile(&rig, API, cx), tile(&rig, UI, cx));

            ask(&rig, 99, true, cx);
            let after_a_grow = (tile(&rig, API, cx), tile(&rig, UI, cx));
            let kept_a_grow = !nobody_asked(&rig, cx);
            ask(&rig, API, true, cx);
            ask(&rig, 99, false, cx);
            let after_a_shrink = (tile(&rig, API, cx), tile(&rig, UI, cx));

            assert_eq!(before, (Height::Small, Height::Small));
            assert_eq!(after_a_grow, before);
            assert!(!kept_a_grow);
            assert_eq!(after_a_shrink, (Height::Tall, Height::Small));
        }

        #[gpui::test]
        fn a_process_terminal_ignores_requests(cx: &mut TestAppContext) {
            let (rig, cx) = rig(Vec::new(), cx);
            let process = TerminalInfo {
                owner: Some(DaemonAgentId(API)),
                name: Some("dev server".to_owned()),
                ..info(30, DaemonKind::Process, "task:7")
            };
            rig.workspace.update_in(cx, |workspace, window, cx| {
                workspace.terminal_changed(&process, window, cx);
            });
            let process_tile = |workspace: &Workspace| {
                let first = workspace.active_task().processes.first().copied();

                first.unwrap_or(TerminalId(u32::MAX))
            };
            let before = height_of(&rig, process_tile, cx);

            ask(&rig, 30, true, cx);
            let named_like_it = height_of(&rig, process_tile, cx);
            ask(&rig, API, true, cx);
            let owner_grown = height_of(&rig, process_tile, cx);

            assert_eq!(before, Height::Process);
            assert_eq!(named_like_it, Height::Process);
            assert_eq!(owner_grown, Height::Process);
            assert_eq!(tile(&rig, API, cx), Height::Tall);
        }

        #[gpui::test]
        fn the_orchestrator_ignores_requests_and_keeps_its_share(cx: &mut TestAppContext) {
            let (rig, cx) = rig(Vec::new(), cx);
            let before = orchestrator_rect(&rig, cx);

            ask(&rig, ORCHESTRATOR, true, cx);
            let asked = orchestrator_rect(&rig, cx);
            let nothing_kept = nobody_asked(&rig, cx);
            ask(&rig, API, true, cx);
            let beside_a_large_worker = orchestrator_rect(&rig, cx);

            let (content, share) = rig.workspace.read_with(cx, |workspace, _| {
                let area = workspace
                    .terminal_area_size()
                    .expect("the area is measured");
                let content = content_rect(to_rect(area), &layout_style(workspace)).size;

                (content, (content.width / CELL * 0.65).floor() * CELL)
            });
            assert_eq!(asked, before);
            assert!(nothing_kept);
            assert_eq!(beside_a_large_worker, before);
            assert!((before.size.width - share).abs() < f32::EPSILON);
            assert!((before.size.height - content.height).abs() < f32::EPSILON);
        }

        #[gpui::test]
        fn a_request_arrives_through_the_daemon(cx: &mut TestAppContext) {
            let (rig, cx) = rig(vec![(99, true), (API, true), (API, false)], cx);

            send_request(&rig, 0);
            send_request(&rig, 1);
            let arrived = wait_until(cx, |cx| asked_large(&rig, API, cx));
            let grown = tile(&rig, API, cx);
            let unknown_left_alone = rig.workspace.read_with(cx, |workspace, _| {
                workspace
                    .data
                    .agents
                    .iter()
                    .filter(|agent| agent.tile_large)
                    .count()
                    == 1
            });
            send_request(&rig, 2);
            let withdrawn = wait_until(cx, |cx| !asked_large(&rig, API, cx));
            let shrunk = tile(&rig, API, cx);

            assert!(arrived, "the grow request never arrived");
            assert_eq!(grown, Height::Tall);
            assert!(unknown_left_alone);
            assert!(withdrawn, "the shrink request never arrived");
            assert_eq!(shrunk, Height::Small);
        }

        #[gpui::test]
        fn a_request_through_the_daemon_skips_a_minimized_worker(cx: &mut TestAppContext) {
            let (rig, cx) = rig(vec![(API, true), (UI, true)], cx);
            minimize(&rig, API, cx);

            send_request(&rig, 0);
            send_request(&rig, 1);
            let later_one = wait_until(cx, |cx| asked_large(&rig, UI, cx));
            restore(&rig, API, cx);

            assert!(later_one, "the second request never arrived");
            assert!(!asked_large(&rig, API, cx));
            assert_eq!(tile(&rig, API, cx), Height::Small);
            assert_eq!(tile(&rig, UI, cx), Height::Tall);
        }

        #[gpui::test]
        fn a_request_is_applied_with_no_window_open(cx: &mut TestAppContext) {
            let (rig, cx) = rig(vec![(API, true)], cx);
            cx.update(|window, _| window.remove_window());
            cx.run_until_parked();
            rig.workspace.update(cx, Workspace::window_closed);

            send_request(&rig, 0);
            let arrived = wait_until(cx, |cx| asked_large(&rig, API, cx));

            assert!(arrived, "the request was lost while no window was open");
            assert!(cx.windows().is_empty());
            assert!(
                rig.workspace
                    .read_with(cx, |workspace, _| workspace.window.is_none())
            );
        }
    }
}
