//! The Review view: the changed files of a task and their diff.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, App, ClickEvent, Context, Div, Entity, FocusHandle, Focusable as _, FontWeight,
    KeyDownEvent, ListAlignment, ListOffset, ListState, Role, ScrollStrategy, SharedString,
    Stateful, StyleRefinement, StyledText, UniformListScrollHandle, WeakEntity, Window, div, list,
    px, uniform_list,
};
use swarm_protocol::{
    Client, CommentId, DiffLine, DiffLineKind, DiffSide, FileChange, FileDiff, Fold, ReviewComment,
    ReviewMark, ReviewSource, StoryMark, StoryView, TaskDiff,
};
use swarm_ui::fonts::MONO_FONT;
use swarm_ui::prelude::*;
use swarm_ui::styles::focus_ring;
use swarm_ui::{IconButtonStyle, Scrollbar, StatusPill, TagTone, ThemeColors};

use crate::actions::{
    CancelComment, CommentOnLine, CreatePullRequest, FILE_TREE_CONTEXT, NextFile, NextLine,
    PreviousFile, PreviousLine, REVIEW_BODY_CONTEXT, REVIEW_CONTEXT, SetUpGithub, ToggleViewed,
    TreeActivate, TreeCollapse, TreeExpand, TreeFirst, TreeLast, TreeNext, TreePrevious,
};
use crate::announce::announce;
use crate::file_tree::{self, Entry, EntryKind, Key, Mark, Move};
use crate::markdown::Markdown;
use crate::model::{AgentKind, TaskId};
use crate::panels::{empty_status, error_alert};
use crate::pull_request::PrOffer;
use crate::review_comments::refusal;
use crate::review_model::{
    AfterLoad, AgentLabel, BodyRows, DiffStyle, FileInfo, FileKey, FileLoad, FileLoads, LinePos,
    LoadKey, Marks, Note, Row, Side, Thread, build_rows, count_comments, file_infos, is_folded,
    plural, sample_lines, thousands, visible_files, worktree_count,
};
#[cfg(test)]
use crate::story_model::StoryModel;
use crate::story_model::{PendingDismissal, PendingMark, PendingSave, Refresh};
use crate::workspace::{View, Workspace};
use swarm_ui::a11y::accessible;

mod comments;
mod highlight;
mod story;

use comments::{Composer, ReplyBox, ReplyFocus};
use highlight::{FileHighlights, Highlights};
pub(crate) use story::Mode;
#[cfg(any(test, feature = "snapshot"))]
pub(crate) use story::Page;
use story::StoryState;

const NAV_WIDTH: f32 = 272.;
const HEADER_HEIGHT: f32 = 46.;
const CARD_HEADER: f32 = 38.;
const CARD_GAP: f32 = 14.;
const LINE_HEIGHT: f32 = 21.;
const NUMBER_WIDTH: f32 = 40.;
const SIGN_WIDTH: f32 = 14.;
/// How far the add-comment button reaches into the gutter; the rest overlaps the code.
const ADD_BUTTON_INSET: f32 = 6.;
/// The place gives way long before the status pill does when the header is short.
const PLACE_SHRINK: f32 = 1_000.;
const NO_NEWLINE: &str = "No newline at end of file";
const SOURCES: [ReviewSource; 2] = [ReviewSource::Live, ReviewSource::Merged];
const STYLES: [DiffStyle; 2] = [DiffStyle::Unified, DiffStyle::Split];

/// A request to scroll to a file, from the Swarm view or the Changes panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Jump {
    /// Goes up with every request, so one request is handled once.
    pub serial: u64,
    pub path: PathBuf,
    pub worktree: Option<PathBuf>,
}

/// What the workspace hands the view.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ReviewInput {
    pub task: TaskId,
    pub source: ReviewSource,
    pub diff: Option<Rc<TaskDiff>>,
    pub filter: Option<AgentLabel>,
    pub agents: Rc<[AgentLabel]>,
    /// Workers that work or wait for the user.
    pub working: usize,
    pub base: SharedString,
    pub branch: SharedString,
    pub approved: Option<u64>,
    /// What an approved task offers next: Create PR, Set up GitHub, or nothing.
    pub offer: PrOffer,
    pub approving: bool,
    pub approve_error: Option<SharedString>,
    pub jump: Option<Jump>,
    /// The comments of the task, oldest first.
    pub comments: Rc<[ReviewComment]>,
    /// Which folded files of the diff the user asked for, and how that went.
    pub loads: Rc<FileLoads>,
    /// Request changes is on its way.
    pub requesting: bool,
    /// The fixed clock of fake data, else the system clock.
    pub fixed_now: Option<u64>,
    /// The review story of the task, on Merged.
    pub story: Option<Rc<StoryView>>,
    /// The checks of the steps of the story.
    pub story_marks: Rc<[StoryMark]>,
    /// The findings of the story that the user marked as not an issue.
    pub story_dismissed: Rc<[String]>,
    /// The story read finished, with a story or without: Story and Files can be chosen.
    pub story_read: bool,
    /// Where the refresh of an out-of-date story stands.
    pub story_refresh: Refresh,
}

impl ReviewInput {
    /// True when the files and rows must be worked out again. New comments alone do
    /// not: see [`ReviewView::place_comments`].
    fn changes_files(&self, other: &Self) -> bool {
        self.task != other.task
            || self.source != other.source
            || self.diff != other.diff
            || self.filter != other.filter
            || self.agents != other.agents
            || self.loads != other.loads
    }
}

/// Where the viewed and folded marks of Review stand against the daemon's copy.
#[derive(Default)]
pub(crate) struct MarksSync {
    /// The tasks whose stored marks were asked for.
    asked: HashSet<swarm_protocol::TaskId>,
    /// The tasks whose stored marks arrived. A save replaces the stored marks, so none
    /// goes out before this.
    loaded: HashSet<swarm_protocol::TaskId>,
    /// The tasks with marks that were not sent. They go out after the next load.
    unsent: HashSet<swarm_protocol::TaskId>,
    /// Tasks with a save on its way; `true` when marks changed since it began.
    saving: HashMap<swarm_protocol::TaskId, bool>,
}

/// What the view tells the workspace.
pub(crate) enum ReviewEvent {
    /// The viewed or folded marks of a task changed, so the daemon stores them.
    MarksChanged(TaskId),
}

impl gpui::EventEmitter<ReviewEvent> for ReviewView {}

/// Where the top of the body sits, so a new diff keeps the reader in place.
struct Anchor {
    key: FileKey,
    row_in_file: usize,
    offset: gpui::Pixels,
}

pub(crate) struct ReviewView {
    workspace: WeakEntity<Workspace>,
    input: Option<ReviewInput>,
    pub(crate) style: DiffStyle,
    selected: HashMap<TaskId, FileKey>,
    /// The digest each viewed file had when it was marked.
    viewed: HashMap<TaskId, HashMap<FileKey, u64>>,
    /// The digest each folded file had when it was folded. A card is folded while its
    /// file has that digest.
    collapsed: HashMap<TaskId, HashMap<FileKey, u64>>,
    handled_jump: u64,
    infos: Rc<[FileInfo]>,
    shown: Rc<[usize]>,
    body: Rc<BodyRows>,
    /// The visible rows of the file tree.
    tree: Rc<[Entry]>,
    /// The folders the user closed, by folder path.
    closed: HashMap<TaskId, HashSet<String>>,
    /// What the tree cursor stands on. Without one it stands on the selected file.
    tree_cursor: HashMap<TaskId, Mark>,
    body_list: ListState,
    nav_scroll: UniformListScrollHandle,
    focus_handle: FocusHandle,
    /// Focus of the file tree, which is one stop for Tab.
    nav_focus: FocusHandle,
    /// Focus of the diff body, where the line cursor keys work.
    body_focus: FocusHandle,
    threads: Rc<[Thread]>,
    /// Open threads per file of the diff.
    open_counts: Rc<[u32]>,
    /// The replies of each top-level comment, as indexes into the comments.
    replies_of: Rc<HashMap<CommentId, Vec<usize>>>,
    parsed: HashMap<CommentId, Rc<Markdown>>,
    cursor: Option<comments::Cursor>,
    composer: Composer,
    reply_boxes: HashMap<CommentId, ReplyBox>,
    /// Failures to show in a card.
    card_errors: HashMap<CommentId, SharedString>,
    /// Resolved threads the user opened.
    unfolded: HashSet<CommentId>,
    /// Focus the comment box at the next frame.
    focus_composer: bool,
    /// Focus the diff body at the next frame.
    focus_body: bool,
    /// Focus a reply field or its button at the next frame.
    focus_reply: Option<ReplyFocus>,
    /// Focus the folded card of a thread once it folds.
    focus_folded: Option<CommentId>,
    /// Redraws the relative times of delivered comments.
    clock: Option<gpui::Task<()>>,
    /// The daemon, which sends the file texts the colors are made from.
    client: Option<Client>,
    /// The syntax colors of the files whose lines were drawn.
    highlights: Highlights,
    /// The Story mode: the story of the shown task and where the user stands in it.
    story: StoryState,
}

fn update_workspace(
    workspace: &WeakEntity<Workspace>,
    cx: &mut App,
    apply: impl FnOnce(&mut Workspace, &mut Context<Workspace>),
) {
    if let Err(error) = workspace.update(cx, apply) {
        log::debug!("the window closed before Review answered: {error}");
    }
}

/// Approve, then once the Merged diff is approved: Create PR, Set up GitHub, or Approved.
fn next_step_button(
    approved: bool,
    enabled: bool,
    offer: PrOffer,
    workspace: WeakEntity<Workspace>,
) -> Button {
    let next = approved
        .then_some(offer)
        .filter(|offer| *offer != PrOffer::None);

    // One id for the whole step, so keyboard focus stays when Approve turns into Create PR.
    match next {
        Some(PrOffer::Create) => Button::new("review-approve", "Create PR")
            .variant(ButtonVariant::Primary)
            .debug_selector(|| "review-create-pr".to_owned())
            .on_click(|_, window, cx| {
                window.dispatch_action(Box::new(CreatePullRequest), cx);
            }),
        Some(_) => Button::new("review-approve", "Set up GitHub")
            .variant(ButtonVariant::Primary)
            .debug_selector(|| "review-set-up-github".to_owned())
            .on_click(|_, window, cx| {
                window.dispatch_action(Box::new(SetUpGithub), cx);
            }),
        None => Button::new(
            "review-approve",
            if approved { "Approved" } else { "Approve" },
        )
        .variant(ButtonVariant::Primary)
        .debug_selector(|| "review-approve".to_owned())
        .when(approved, |button| button.icon(IconName::Check))
        .disabled(!enabled)
        .on_click(move |_, _, cx| {
            update_workspace(&workspace, cx, Workspace::approve_review);
        }),
    }
}

impl ReviewView {
    pub(crate) fn new(workspace: WeakEntity<Workspace>, cx: &mut Context<Self>) -> Self {
        Self {
            workspace,
            input: None,
            style: DiffStyle::default(),
            selected: HashMap::new(),
            viewed: HashMap::new(),
            collapsed: HashMap::new(),
            handled_jump: 0,
            infos: Rc::from([]),
            shown: Rc::from([]),
            body: Rc::default(),
            tree: Rc::from([]),
            closed: HashMap::new(),
            tree_cursor: HashMap::new(),
            body_list: ListState::new(0, ListAlignment::Top, px(400.)),
            nav_scroll: UniformListScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            nav_focus: cx.focus_handle().tab_stop(true),
            body_focus: cx.focus_handle().tab_stop(true),
            threads: Rc::from([]),
            open_counts: Rc::from([]),
            replies_of: Rc::default(),
            parsed: HashMap::new(),
            cursor: None,
            composer: Composer::new(cx),
            reply_boxes: HashMap::new(),
            card_errors: HashMap::new(),
            unfolded: HashSet::new(),
            focus_composer: false,
            focus_body: false,
            focus_reply: None,
            focus_folded: None,
            clock: None,
            client: None,
            highlights: Highlights::default(),
            story: StoryState::new(cx),
        }
    }

    /// Gives the view the daemon connection, or takes it away.
    pub(crate) fn set_client(&mut self, client: Option<Client>) {
        self.client = client;
    }

    /// The handle that gets focus when Review opens: the body that is shown, the story or
    /// the diff.
    pub(crate) fn body_focus(&self) -> &FocusHandle {
        if self.story_shows() {
            self.story_focus()
        } else {
            &self.body_focus
        }
    }

    /// Moves focus from the body that is hidden to the one that is shown, so a switch
    /// between Story and Files, or a story that arrives, does not leave the keys dead.
    fn follow_shown_body(&self, window: &mut Window, cx: &mut Context<Self>) {
        let story = self.story_shows();
        let hidden = if story {
            &self.body_focus
        } else {
            self.story_focus()
        };

        if hidden.is_focused(window) {
            window.focus(self.body_focus(), cx);
        }
    }

    fn diff(&self) -> Option<&Rc<TaskDiff>> {
        self.input.as_ref()?.diff.as_ref()
    }

    fn task(&self) -> Option<TaskId> {
        self.input.as_ref().map(|input| input.task)
    }

    /// Takes what the workspace shows now. Only changed input redoes any work.
    pub(crate) fn show(&mut self, input: ReviewInput, cx: &mut Context<Self>) {
        if self.input.as_ref() == Some(&input) {
            return;
        }

        let previous = self.input.replace(input.clone());
        let same_scope = previous
            .as_ref()
            .is_some_and(|old| old.task == input.task && old.source == input.source);

        if !same_scope {
            self.highlights.clear();
        }

        if previous
            .as_ref()
            .is_none_or(|old| old.changes_files(&input))
        {
            self.follow_composer();
            self.rebuild(same_scope);
        } else if previous
            .as_ref()
            .is_some_and(|old| old.comments != input.comments)
        {
            self.place_comments();
            self.after_card_change();
        }

        let notes = self.story_notes();
        self.story.sync(&input, &notes);
        self.apply_jump(&input);
        self.sync_clock(cx);
        cx.notify();
    }

    /// Marks every file of the approved diff viewed and folds it, each at its digest. A file
    /// that changes later has another digest, so it is open and unviewed again.
    pub(crate) fn mark_approved(&mut self, task: TaskId, diff: &TaskDiff, cx: &mut Context<Self>) {
        let viewed = self.viewed.entry(task).or_default();
        let collapsed = self.collapsed.entry(task).or_default();

        for info in file_infos(diff) {
            viewed.insert(info.key.clone(), info.digest);
            collapsed.insert(info.key, info.digest);
        }

        self.after_card_change();
        cx.emit(ReviewEvent::MarksChanged(task));
        cx.notify();
    }

    /// Takes the marks the daemon stored. A mark made in this session wins.
    pub(crate) fn load_marks(
        &mut self,
        task: TaskId,
        marks: Vec<ReviewMark>,
        cx: &mut Context<Self>,
    ) {
        let viewed = self.viewed.entry(task).or_default();
        let collapsed = self.collapsed.entry(task).or_default();

        for mark in marks {
            let key = (mark.worktree, mark.path);

            if let Some(digest) = mark.viewed {
                viewed.entry(key.clone()).or_insert(digest);
            }
            if let Some(digest) = mark.folded {
                collapsed.entry(key).or_insert(digest);
            }
        }

        self.after_card_change();
        cx.notify();
    }

    /// The marks of a task, for the daemon to store.
    pub(crate) fn marks_of(&self, task: TaskId) -> Vec<ReviewMark> {
        let viewed = self.viewed.get(&task);
        let collapsed = self.collapsed.get(&task);

        let mut keys: Vec<&FileKey> = viewed
            .into_iter()
            .chain(collapsed)
            .flat_map(HashMap::keys)
            .collect();
        keys.sort();
        keys.dedup();

        keys.into_iter()
            .map(|key| ReviewMark {
                worktree: key.0.clone(),
                path: key.1.clone(),
                viewed: viewed.and_then(|marks| marks.get(key)).copied(),
                folded: collapsed.and_then(|marks| marks.get(key)).copied(),
            })
            .collect()
    }

    /// Takes the viewer back to an empty state, for a tab with no diff.
    pub(crate) fn clear(&mut self, cx: &mut Context<Self>) {
        if self.input.is_none() {
            return;
        }

        self.input = None;
        self.clock = None;
        self.rebuild(false);
        cx.notify();
    }

    fn rebuild(&mut self, keep_scroll: bool) {
        let anchor = keep_scroll.then(|| self.top_anchor()).flatten();

        let Some(input) = self.input.clone() else {
            self.clear_rows();
            return;
        };
        let Some(diff) = input.diff.as_ref() else {
            self.clear_rows();
            return;
        };

        self.infos = file_infos(diff).into();
        self.shown = visible_files(diff, input.filter.as_ref().map(|agent| agent.id)).into();
        self.rebuild_nav();
        self.place_comments();
        self.rebuild_rows(anchor);
    }

    fn clear_rows(&mut self) {
        self.infos = Rc::from([]);
        self.shown = Rc::from([]);
        self.tree = Rc::from([]);
        self.body = Rc::default();
        self.threads = Rc::from([]);
        self.body_list.reset(0);
    }

    fn rebuild_nav(&mut self) {
        let Some(input) = &self.input else {
            return;
        };
        let Some(diff) = &input.diff else {
            return;
        };
        let closed = self.closed.get(&input.task).cloned().unwrap_or_default();

        self.tree = file_tree::build(&diff.files, &self.shown, &input.agents, &closed).into();
    }

    fn rebuild_rows(&mut self, anchor: Option<Anchor>) {
        let Some(input) = &self.input else {
            return;
        };
        let Some(diff) = &input.diff else {
            return;
        };
        let collapsed = self.collapsed.get(&input.task);
        let loads = Rc::clone(&input.loads);
        let marks = Marks {
            threads: Rc::clone(&self.threads),
            composer: self.composer_at(),
        };

        self.body = Rc::new(build_rows(
            diff,
            &self.infos,
            &self.shown,
            (
                |file| {
                    self.infos.get(file).is_some_and(|info| {
                        collapsed.and_then(|marks| marks.get(&info.key)) == Some(&info.digest)
                    })
                },
                |file| {
                    diff.files
                        .get(file)
                        .is_some_and(|data| is_folded(data, &loads))
                },
            ),
            self.style,
            &marks,
        ));
        self.body_list.reset(self.body.rows.len());

        if let Some(anchor) = anchor {
            self.restore(&anchor);
        }
    }

    fn top_anchor(&self) -> Option<Anchor> {
        let top = self.body_list.logical_scroll_top();
        let file = self.body.rows.get(top.item_ix)?.file()?;
        let start = (*self.body.headers.get(file)?)?;

        Some(Anchor {
            key: self.infos.get(file)?.key.clone(),
            row_in_file: top.item_ix.saturating_sub(start),
            offset: top.offset_in_item,
        })
    }

    fn restore(&self, anchor: &Anchor) {
        let Some(file) = self.infos.iter().position(|info| info.key == anchor.key) else {
            return;
        };
        let Some(range) = self.body.range_of(file) else {
            return;
        };

        let row = (range.start + anchor.row_in_file).min(range.end.saturating_sub(1));
        let offset = if row == range.start + anchor.row_in_file {
            anchor.offset
        } else {
            px(0.)
        };

        self.body_list.scroll_to(ListOffset {
            item_ix: row,
            offset_in_item: offset,
        });
    }

    fn apply_jump(&mut self, input: &ReviewInput) {
        let Some(jump) = &input.jump else {
            return;
        };
        let Some(diff) = &input.diff else {
            return;
        };
        if jump.serial <= self.handled_jump {
            return;
        }
        self.handled_jump = jump.serial;
        self.story.set_mode(input.task, Mode::Files);

        let matches = |index: &&usize| {
            diff.files.get(**index).is_some_and(|file| {
                file.path == jump.path
                    && jump
                        .worktree
                        .as_ref()
                        .is_none_or(|worktree| *worktree == file.worktree)
            })
        };
        let Some(file) = self.shown.iter().find(matches).copied() else {
            return;
        };

        self.reveal(file);
        self.select(file);
    }

    /// Opens the closed folders above a file, so its row shows.
    fn reveal(&mut self, file: usize) {
        let (Some(task), Some(data)) = (self.task(), self.diff().and_then(|d| d.files.get(file)))
        else {
            return;
        };
        let path = data.path.clone();
        let Some(closed) = self.closed.get_mut(&task) else {
            return;
        };
        let before = closed.len();

        closed.retain(|folder| !path.starts_with(folder));

        if closed.len() != before {
            self.rebuild_nav();
        }
    }

    /// Switches to Files and shows a file of the Merged diff at the top of the body, for the
    /// Other changes of a story. A file the diff does not hold only switches.
    fn show_in_files(&mut self, path: &str, cx: &mut Context<Self>) {
        self.story_set_mode(Mode::Files, cx);

        let file = self.shown.iter().copied().find(|file| {
            self.infos
                .get(*file)
                .is_some_and(|info| info.path.as_ref() == path)
        });

        if let Some(file) = file {
            self.reveal(file);
            self.select(file);
        }
    }

    /// Selects the file and shows it at the top of the body.
    fn select(&mut self, file: usize) {
        if self.mark_selected(file) {
            self.scroll_to_file(file);
        }
    }

    /// Makes the file the selected one and puts the tree cursor on it, without scrolling.
    /// False when the view holds no such file.
    fn mark_selected(&mut self, file: usize) -> bool {
        let (Some(task), Some(info)) = (self.task(), self.infos.get(file)) else {
            return false;
        };

        // A line cursor left on another file would pull the next arrow key back to it.
        if self
            .cursor
            .as_ref()
            .is_some_and(|cursor| cursor.key != info.key)
        {
            self.cursor = None;
        }

        self.selected.insert(task, info.key.clone());
        self.tree_cursor.insert(task, Mark::File(info.key.clone()));
        self.story.pick(task);

        true
    }

    /// Keeps the keyboard where it was when a folded file starts to load: the Show diff
    /// button goes away, so focus moves to the body and the file stays the selected one.
    fn stay_on_file(&mut self, file: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.mark_selected(file);
        self.scroll_nav_to_cursor();
        window.focus(&self.body_focus, cx);
        cx.notify();
    }

    fn scroll_to_file(&self, file: usize) {
        if let Some(Some(row)) = self.body.headers.get(file) {
            self.body_list.scroll_to(ListOffset {
                item_ix: *row,
                offset_in_item: px(0.),
            });
        }

        self.scroll_nav_to_cursor();
    }

    fn scroll_nav_to_cursor(&self) {
        if let Some(row) = self.cursor_row() {
            self.nav_scroll.scroll_to_item(row, ScrollStrategy::Nearest);
        }
    }

    /// The row of the tree cursor: where the user moved it, else the selected file.
    fn cursor_row(&self) -> Option<usize> {
        let task = self.task()?;
        let diff = self.diff()?;
        let mark = self.tree_cursor.get(&task).cloned().or_else(|| {
            let info = self.infos.get(self.selected_file()?)?;

            Some(Mark::File(info.key.clone()))
        })?;

        file_tree::row_of(&self.tree, &diff.files, &mark)
    }

    /// Puts the tree cursor on a row.
    fn put_cursor(&mut self, row: usize, cx: &mut Context<Self>) {
        let (Some(task), Some(diff), Some(entry)) = (self.task(), self.diff(), self.tree.get(row))
        else {
            return;
        };
        let Some(mark) = file_tree::mark_of(entry, &diff.files) else {
            return;
        };

        self.tree_cursor.insert(task, mark);
        self.scroll_nav_to_cursor();
        cx.notify();
    }

    /// Opens or closes the folder of a row. The cursor stays on it.
    fn set_folder_open(&mut self, row: usize, open: bool, cx: &mut Context<Self>) {
        let (Some(task), Some(entry)) = (self.task(), self.tree.get(row)) else {
            return;
        };
        let folder = entry.folder.to_string();
        let closed = self.closed.entry(task).or_default();

        if open {
            closed.remove(&folder);
        } else {
            closed.insert(folder.clone());
        }

        self.tree_cursor.insert(task, Mark::Folder(folder));
        self.rebuild_nav();
        self.scroll_nav_to_cursor();
        cx.notify();
    }

    /// What an arrow key does in the tree.
    fn move_tree(&mut self, key: Key, cx: &mut Context<Self>) {
        match file_tree::step(&self.tree, self.cursor_row(), key) {
            Move::Select(row) => self.put_cursor(row, cx),
            Move::Open(row) => self.set_folder_open(row, true, cx),
            Move::Close(row) => self.set_folder_open(row, false, cx),
            Move::Stay => {}
        }
    }

    /// Enter or Space: opens the file under the cursor in the diff, or toggles the folder.
    fn activate_row(&mut self, row: usize, cx: &mut Context<Self>) {
        match self.tree.get(row).map(|entry| entry.kind.clone()) {
            Some(EntryKind::File { file }) => self.select_file(file, cx),
            Some(EntryKind::Folder { open }) => self.set_folder_open(row, !open, cx),
            None => {}
        }
    }

    fn activate_cursor(&mut self, cx: &mut Context<Self>) {
        if let Some(row) = self.cursor_row() {
            self.activate_row(row, cx);
        }
    }

    /// The index in the diff of the selected file: the one picked, else the first shown.
    pub(crate) fn selected_file(&self) -> Option<usize> {
        let task = self.task()?;
        let picked = self.selected.get(&task).and_then(|key| {
            self.shown
                .iter()
                .find(|file| self.infos[**file].key == *key)
        });

        picked.or_else(|| self.shown.first()).copied()
    }

    fn is_viewed(&self, task: TaskId, file: usize) -> bool {
        let Some(info) = self.infos.get(file) else {
            return false;
        };

        self.viewed
            .get(&task)
            .and_then(|viewed| viewed.get(&info.key))
            .is_some_and(|digest| *digest == info.digest)
    }

    pub(crate) fn viewed_count(&self) -> usize {
        let Some(task) = self.task() else {
            return 0;
        };

        self.shown
            .iter()
            .filter(|file| self.is_viewed(task, **file))
            .count()
    }

    #[cfg(test)]
    pub(crate) fn is_file_viewed(&self, file: usize) -> bool {
        self.task().is_some_and(|task| self.is_viewed(task, file))
    }

    #[cfg(test)]
    pub(crate) fn is_collapsed(&self, file: usize) -> bool {
        let (Some(task), Some(info)) = (self.task(), self.infos.get(file)) else {
            return false;
        };

        self.collapsed
            .get(&task)
            .and_then(|marks| marks.get(&info.key))
            == Some(&info.digest)
    }

    #[cfg(test)]
    pub(crate) fn rows(&self) -> &[Row] {
        &self.body.rows
    }

    #[cfg(test)]
    pub(crate) fn shown_files(&self) -> &[usize] {
        &self.shown
    }

    /// How the lines of a folded file stand, for tests.
    #[cfg(test)]
    pub(crate) fn load_of(&self, file: usize) -> Option<FileLoad> {
        let info = self.infos.get(file)?;

        self.input.as_ref()?.loads.get(&info.key).cloned()
    }

    #[cfg(test)]
    pub(crate) fn tree_rows(&self) -> &[Entry] {
        &self.tree
    }

    #[cfg(test)]
    pub(crate) fn tree_cursor_row(&self) -> Option<usize> {
        self.cursor_row()
    }

    #[cfg(test)]
    pub(crate) fn tree_focus(&self) -> &FocusHandle {
        &self.nav_focus
    }

    pub(crate) fn toggle_viewed(&mut self, file: usize, cx: &mut Context<Self>) {
        let (Some(task), Some(info)) = (self.task(), self.infos.get(file)) else {
            return;
        };
        let (key, digest) = (info.key.clone(), info.digest);
        let viewed = self.is_viewed(task, file);

        let marks = self.viewed.entry(task).or_default();
        let collapsed = self.collapsed.entry(task).or_default();

        if viewed {
            marks.remove(&key);
            collapsed.remove(&key);
        } else {
            marks.insert(key.clone(), digest);
            collapsed.insert(key, digest);
        }

        self.after_card_change();
        cx.emit(ReviewEvent::MarksChanged(task));
        cx.notify();
    }

    pub(crate) fn toggle_collapsed(&mut self, file: usize, cx: &mut Context<Self>) {
        let (Some(task), Some(info)) = (self.task(), self.infos.get(file)) else {
            return;
        };
        let (key, digest) = (info.key.clone(), info.digest);
        let collapsed = self.collapsed.entry(task).or_default();

        if collapsed.get(&key) == Some(&digest) {
            collapsed.remove(&key);
        } else {
            collapsed.insert(key, digest);
        }

        self.story.pick(task);
        self.after_card_change();
        cx.emit(ReviewEvent::MarksChanged(task));
        cx.notify();
    }

    fn after_card_change(&mut self) {
        let anchor = self.top_anchor();

        self.rebuild_rows(anchor);
        self.story_refresh();
    }

    pub(crate) fn select_file(&mut self, file: usize, cx: &mut Context<Self>) {
        self.select(file);
        cx.notify();
    }

    pub(crate) fn next_file(&mut self, cx: &mut Context<Self>) {
        if self.story_shows() {
            self.story_move(1, cx);
        } else {
            self.step_file(1, cx);
        }
    }

    pub(crate) fn previous_file(&mut self, cx: &mut Context<Self>) {
        if self.story_shows() {
            self.story_move(-1, cx);
        } else {
            self.step_file(-1, cx);
        }
    }

    fn step_file(&mut self, step: isize, cx: &mut Context<Self>) {
        let Some(current) = self.selected_file() else {
            return;
        };
        let position = self
            .shown
            .iter()
            .position(|file| *file == current)
            .unwrap_or(0);
        let target = position
            .saturating_add_signed(step)
            .min(self.shown.len().saturating_sub(1));

        if let Some(file) = self.shown.get(target).copied() {
            self.select_file(file, cx);
        }
    }

    pub(crate) fn toggle_selected_viewed(&mut self, cx: &mut Context<Self>) {
        if self.story_shows() {
            self.story_toggle_reviewed(cx);
        } else if let Some(file) = self.selected_file() {
            self.toggle_viewed(file, cx);
        }
    }

    pub(crate) fn set_style(&mut self, style: DiffStyle, cx: &mut Context<Self>) {
        if self.style == style {
            return;
        }

        self.style = style;
        self.after_card_change();
        cx.notify();
    }
}

/// The status of the agents, as text in the tree. It is not a live region: the count would be
/// spoken at every change while the user reads a diff.
fn header_pill(working: usize) -> Stateful<Div> {
    let label = pill_label(working);
    let pill = if working == 0 {
        StatusPill::new(AgentStatus::Done)
    } else {
        StatusPill::new(AgentStatus::Blocked)
    }
    .label(label.clone())
    .truncate();

    div()
        .id("review-agents-status")
        .role(Role::Label)
        .aria_value(label)
        .min_w_0()
        .child(pill)
}

/// Speaks the move to none working, and nothing else.
fn agents_done_region(working: usize) -> LiveRegion {
    let value = if working == 0 { "All agents done" } else { "" };

    LiveRegion::status("review-agents-done", value)
}

fn pill_label(count: usize) -> SharedString {
    if count == 0 {
        "All agents done".into()
    } else if count == 1 {
        "1 agent working".into()
    } else {
        format!("{count} agents working").into()
    }
}

fn kind_icon(kind: AgentKind) -> IconName {
    match kind {
        AgentKind::ClaudeCode => IconName::ClaudeCode,
        AgentKind::Codex => IconName::Codex,
    }
}

/// The tag text of a folded file.
fn fold_label(fold: Fold) -> &'static str {
    match fold {
        Fold::Lock => "Lock file",
        Fold::Generated => "Generated",
        Fold::Large => "Large diff",
    }
}

fn counts(additions: u32, deletions: u32, size: LabelSize) -> Div {
    h_flex()
        .flex_none()
        .gap(px(4.))
        .child(
            Label::new(format!("+{additions}"))
                .mono()
                .size(size)
                .color(Color::Add),
        )
        .child(
            Label::new(format!("\u{2212}{deletions}"))
                .mono()
                .size(size)
                .color(Color::Del),
        )
}

/// What a screen reader says for a file header: the colors and tags say the rest.
fn header_label(
    path: &str,
    file: &FileDiff,
    agent: Option<&str>,
    comments: u32,
    fold: Option<&str>,
) -> String {
    let change = match file.change {
        FileChange::Added => Some("Added".to_owned()),
        FileChange::Deleted => Some("Deleted".to_owned()),
        FileChange::Modified => None,
    };

    [
        Some(path.to_owned()),
        change,
        Some(plural(file.additions, "addition", "additions")),
        Some(plural(file.deletions, "deletion", "deletions")),
        agent.map(|agent| format!("by {agent}")),
        (comments > 0).then(|| plural(comments, "comment", "comments")),
        fold.map(str::to_owned),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(", ")
}

/// The button's text, and what a screen reader says instead of the dot.
fn request_changes_labels(pending: u32) -> (String, String) {
    if pending == 0 {
        return ("Request changes".to_owned(), "Request changes".to_owned());
    }

    (
        format!("Request changes \u{b7} {pending}"),
        format!(
            "Request changes, {}",
            plural(pending, "comment", "comments")
        ),
    )
}

/// How much of the diff the user has viewed.
fn progress_bar(viewed: usize, total: usize, colors: &ThemeColors) -> Stateful<Div> {
    progress_meter(
        "review-progress",
        format!("{viewed} of {total} files viewed"),
        (viewed, total),
        colors,
    )
}

/// A thin bar with `done` of `total` filled.
fn progress_meter(
    id: &'static str,
    label: String,
    (viewed, total): (usize, usize),
    colors: &ThemeColors,
) -> Stateful<Div> {
    let fraction = if total == 0 {
        0.
    } else {
        f32::from(u16::try_from(viewed).unwrap_or(u16::MAX))
            / f32::from(u16::try_from(total).unwrap_or(u16::MAX))
    };
    let count = |value: usize| f64::from(u32::try_from(value).unwrap_or(u32::MAX));

    div()
        .id(id)
        .debug_selector(|| id.to_owned())
        .role(Role::ProgressIndicator)
        .aria_label(label)
        .aria_min_numeric_value(0.)
        .aria_max_numeric_value(count(total))
        .aria_numeric_value(count(viewed))
        .mx(px(8.))
        .mt(px(4.))
        .mb(px(10.))
        .h(px(3.))
        .rounded(px(2.))
        .bg(colors.soft)
        .child(
            div()
                .h(px(3.))
                .w(gpui::relative(fraction))
                .rounded(px(2.))
                .bg(colors.fg),
        )
}

fn centered(text: &'static str) -> Div {
    div()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .child(empty_status("review-state", text))
}

impl Render for ReviewView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors().clone();

        self.settle_colors(cx);
        self.follow_shown_body(window, cx);

        if std::mem::take(&mut self.focus_composer) {
            window.focus(&self.composer.input.focus_handle(cx), cx);
        } else if std::mem::take(&mut self.focus_body) {
            window.focus(self.body_focus(), cx);
        } else {
            self.apply_reply_focus(window, cx);
        }

        let root = h_flex()
            .id("review-view")
            .key_context(REVIEW_CONTEXT)
            .track_focus(&self.focus_handle)
            .size_full()
            .on_action(cx.listener(|this, _: &NextFile, _, cx| this.next_file(cx)))
            .on_action(cx.listener(|this, _: &PreviousFile, _, cx| this.previous_file(cx)))
            .on_action(cx.listener(|this, _: &ToggleViewed, _, cx| {
                this.toggle_selected_viewed(cx);
            }))
            .on_action(cx.listener(|this, _: &CommentOnLine, _, cx| this.comment_on_line(cx)))
            .on_action(cx.listener(|this, _: &CancelComment, _, cx| this.cancel_composer(cx)));

        let Some(input) = self.input.clone() else {
            return root
                .child(self.empty_body("No changes", &colors))
                .into_any_element();
        };

        let story = self.story_shows();
        let nav = if story {
            self.story_nav(&colors, cx)
        } else {
            self.nav_panel(&input, &colors, cx)
        };
        let body = if story {
            self.story_body(window, &colors, cx)
        } else {
            self.body_area(&input, &colors, cx)
        };

        root.child(nav)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(self.header_bar(&input, &colors, cx))
                    .children(self.story_banner(&input, &colors))
                    .child(body),
            )
            .into_any_element()
    }
}

impl ReviewView {
    fn nav_panel(
        &self,
        input: &ReviewInput,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let total = self.shown.len();
        let viewed = self.viewed_count();
        let workspace = self.workspace.clone();

        let summary = h_flex()
            .h(px(24.))
            .px(px(8.))
            .child(
                Label::new(plural(
                    u32::try_from(total).unwrap_or(u32::MAX),
                    "file",
                    "files",
                ))
                .size(LabelSize::Small)
                .weight(FontWeight::MEDIUM)
                .accessible("review-nav-files"),
            )
            .child(div().flex_1())
            .child(
                Label::new(format!("{viewed} / {total} viewed"))
                    .mono()
                    .size(LabelSize::XSmall)
                    .color(Color::Faint),
            );

        let progress = progress_bar(viewed, total, colors);

        let chip = input.filter.as_ref().map(|agent| {
            let name = agent.name.clone();
            let workspace = workspace.clone();
            let nav_focus = self.nav_focus.clone();

            h_flex().px(px(8.)).pb(px(8.)).child(
                accessible(
                    h_flex()
                        .id("review-filter")
                        .debug_selector(|| "review-filter".to_owned()),
                    Role::Button,
                    format!("Remove filter, {name}"),
                )
                .focusable()
                .tab_stop(true)
                .cursor_pointer()
                .h(px(24.))
                .pl(px(8.))
                .pr(px(6.))
                .gap(px(6.))
                .rounded(px(6.))
                .bg(colors.soft)
                .hover({
                    let active = colors.active;
                    move |style| style.bg(active)
                })
                .focus_visible({
                    let accent = colors.accent;
                    move |style| focus_ring(style, accent)
                })
                .on_click(move |_, window, cx| {
                    // The chip goes away, so focus moves on to the file tree.
                    window.focus(&nav_focus, cx);
                    update_workspace(&workspace, cx, |workspace, cx| {
                        workspace.clear_review_agent(cx);
                    });
                })
                .child(Icon::new(kind_icon(agent.kind)).size(IconSize::Small))
                .child(Label::new(name).size(LabelSize::Small))
                .child(
                    Icon::new(IconName::Close)
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                ),
            )
        });

        let items = uniform_list(
            "review-nav-list",
            self.tree.len(),
            cx.processor(|this, range: Range<usize>, window, cx| this.nav_items(range, window, cx)),
        )
        .track_scroll(&self.nav_scroll)
        .size_full();

        let tree = accessible(
            div()
                .id("review-tree")
                .debug_selector(|| "review-tree".to_owned()),
            Role::Tree,
            "File tree",
        )
        .key_context(FILE_TREE_CONTEXT)
        .track_focus(&self.nav_focus)
        .on_action(cx.listener(|this, _: &TreePrevious, _, cx| this.move_tree(Key::Up, cx)))
        .on_action(cx.listener(|this, _: &TreeNext, _, cx| this.move_tree(Key::Down, cx)))
        .on_action(cx.listener(|this, _: &TreeCollapse, _, cx| this.move_tree(Key::Left, cx)))
        .on_action(cx.listener(|this, _: &TreeExpand, _, cx| this.move_tree(Key::Right, cx)))
        .on_action(cx.listener(|this, _: &TreeFirst, _, cx| this.move_tree(Key::First, cx)))
        .on_action(cx.listener(|this, _: &TreeLast, _, cx| this.move_tree(Key::Last, cx)))
        .on_action(cx.listener(|this, _: &TreeActivate, _, cx| this.activate_cursor(cx)))
        .flex_1()
        .min_h_0()
        .px(px(4.))
        .child(items);

        v_flex()
            .id("review-nav")
            .role(Role::Navigation)
            .aria_label("Changed files")
            .w(px(NAV_WIDTH))
            .flex_none()
            .h_full()
            .pt(px(12.))
            .pb(px(10.))
            .border_r_1()
            .border_color(colors.line)
            .child(div().px(px(8.)).child(summary))
            .child(div().px(px(8.)).child(progress))
            .children(chip.map(|chip| div().px(px(8.)).child(chip)))
            .child(div().h(px(4.)))
            .child(tree)
            .into_any_element()
    }

    fn nav_items(
        &mut self,
        range: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let colors = cx.theme().colors().clone();
        let Some(task) = self.task() else {
            return Vec::new();
        };
        let cursor = self.cursor_row();
        let ring = self.nav_focus.is_focused(window) && window.last_input_was_keyboard();
        let tree = Rc::clone(&self.tree);
        let mut elements = Vec::new();

        for position in range {
            let Some(entry) = tree.get(position) else {
                continue;
            };
            let selected = (cursor == Some(position), ring);
            let row = self.nav_row(position, entry, selected, task, &colors, cx);

            elements
                .push(row.map_or_else(|| div().into_any_element(), IntoElement::into_any_element));
        }

        elements
    }

    fn nav_row(
        &self,
        position: usize,
        entry: &Entry,
        selected: (bool, bool),
        task: TaskId,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> Option<TreeRow> {
        match &entry.kind {
            EntryKind::Folder { open } => {
                Some(Self::nav_folder(position, entry, *open, selected, cx))
            }
            EntryKind::File { file } => {
                self.nav_file(position, entry, *file, selected, task, colors, cx)
            }
        }
    }

    fn nav_folder(
        position: usize,
        entry: &Entry,
        open: bool,
        (selected, ring): (bool, bool),
        cx: &mut Context<Self>,
    ) -> TreeRow {
        TreeRow::new(("review-nav-row", position), entry.name.clone())
            .debug_selector(|| format!("review-nav-folder-{position}"))
            .level(entry.level)
            .position_in_set(entry.position_in_set, entry.size_of_set)
            .folder(open)
            .file_icon(entry.file_icon())
            .toggle_state(selected)
            .ring(selected && ring)
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.nav_focus.focus(window, cx);
                this.set_folder_open(position, !open, cx);
            }))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one row needs its place, its data and the theme"
    )]
    fn nav_file(
        &self,
        position: usize,
        entry: &Entry,
        file: usize,
        (selected, ring): (bool, bool),
        task: TaskId,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> Option<TreeRow> {
        let (diff, info) = (self.diff()?, self.infos.get(file)?);
        let data = diff.files.get(file)?;
        let viewed = self.is_viewed(task, file);
        let (warn, warn_bg) = (colors.warn, colors.warn_bg);

        let open = self.open_counts.get(file).copied().unwrap_or(0);
        let label = format!(
            "{}, {}, {}{}{}{}",
            info.path,
            plural(data.additions, "addition", "additions"),
            plural(data.deletions, "deletion", "deletions"),
            entry
                .agent
                .as_ref()
                .map_or_else(String::new, |agent| format!(", {agent}")),
            if open > 0 {
                format!(", {}", plural(open, "open comment", "open comments"))
            } else {
                String::new()
            },
            if viewed { ", viewed" } else { "" }
        );

        let end = h_flex()
            .flex_none()
            .gap(px(8.))
            .children(entry.agent.clone().map(|agent| {
                Label::new(agent)
                    .size(LabelSize::XSmall)
                    .color(Color::Muted)
                    .truncate()
            }))
            .child(counts(data.additions, data.deletions, LabelSize::XSmall))
            .when(open > 0, |row| {
                row.child(
                    div()
                        .id(("review-nav-open", position))
                        .debug_selector(|| format!("review-nav-open-{file}"))
                        .flex_none()
                        .px(px(5.))
                        .rounded(px(8.))
                        .bg(warn_bg)
                        .child(
                            Label::new(open.to_string())
                                .mono()
                                .size(LabelSize::XSmall)
                                .weight(FontWeight::MEDIUM)
                                .color(Color::Custom(warn)),
                        ),
                )
            })
            .child(div().w(px(12.)).flex_none().when(viewed, |slot| {
                slot.child(
                    Icon::new(IconName::Check)
                        .size(IconSize::Small)
                        .color(Color::Ok),
                )
            }));

        Some(
            TreeRow::new(("review-nav-row", position), info.name.clone())
                .debug_selector(|| format!("review-nav-file-{file}"))
                .accessible_label(label)
                .file_icon(entry.file_icon())
                .level(entry.level)
                .position_in_set(entry.position_in_set, entry.size_of_set)
                .label_color(if viewed { Color::Muted } else { Color::Default })
                .toggle_state(selected)
                .ring(selected && ring)
                .end_slot(end)
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.nav_focus.focus(window, cx);
                    this.select_file(file, cx);
                })),
        )
    }

    fn header_bar(
        &self,
        input: &ReviewInput,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let pill = header_pill(input.working);

        let (place, counts) = Self::summary(input);

        let workspace = self.workspace.clone();
        let source = SegmentedControl::new("review-source", "Source", ["Live", "Merged"])
            .selected(
                SOURCES
                    .iter()
                    .position(|source| *source == input.source)
                    .unwrap_or(0),
            )
            .debug_selector(|| "review-source".to_owned())
            .on_select(move |index, _, cx| {
                let Some(source) = SOURCES.get(index).copied() else {
                    return;
                };

                update_workspace(&workspace, cx, |workspace, cx| {
                    workspace.set_review_source(source, cx);
                });
            });

        let view = cx.entity();
        let style = SegmentedControl::new("review-style", "Diff style", ["Unified", "Split"])
            .selected(
                STYLES
                    .iter()
                    .position(|style| *style == self.style)
                    .unwrap_or(0),
            )
            .debug_selector(|| "review-style".to_owned())
            .on_select(move |index, _, cx| {
                let Some(style) = STYLES.get(index).copied() else {
                    return;
                };

                view.update(cx, |this, cx| this.set_style(style, cx));
            });

        let show = self.story_switch(cx);
        let style = (!self.story_shows()).then_some(style);

        let loaded = input.diff.as_ref().map(|diff| diff.fingerprint);
        let merged = input.source == ReviewSource::Merged;
        let pending = count_comments(&input.comments).pending;
        let approved = merged && loaded.is_some() && input.approved == loaded;
        let enabled = merged && loaded.is_some() && !approved && !input.approving && pending == 0;

        let request_workspace = self.workspace.clone();
        let request = merged.then(|| {
            let (label, spoken) = request_changes_labels(pending);

            Button::new("review-request-changes", label)
                .accessible_label(spoken)
                .variant(ButtonVariant::Secondary)
                .debug_selector(|| "review-request-changes".to_owned())
                .disabled(pending == 0 || input.requesting)
                .on_click(move |_, _, cx| {
                    update_workspace(&request_workspace, cx, Workspace::request_review_changes);
                })
        });

        let approve = next_step_button(approved, enabled, input.offer, self.workspace.clone());

        let error = input.approve_error.clone().map(|message| {
            div()
                .max_w(px(260.))
                .min_w_0()
                .child(error_alert("review-approve-error", message))
        });

        h_flex()
            .h(px(HEADER_HEIGHT))
            .flex_none()
            .gap(px(12.))
            .pl(px(16.))
            .pr(px(12.))
            .border_b_1()
            .border_color(colors.line)
            .child(div().min_w_0().child(pill).child(announce(
                "review-agents-done",
                agents_done_region(input.working),
            )))
            .child(place)
            .children(counts)
            .child(div().flex_1())
            .children(show)
            .child(source)
            .children(style)
            .children(error)
            .children(request)
            .child(approve)
            .into_any_element()
    }

    /// The place the diff is from, which shrinks with an ellipsis, and the totals,
    /// which never do. The place pulls the totals 8 px closer than the header gap.
    fn summary(input: &ReviewInput) -> (Stateful<Div>, Option<Stateful<Div>>) {
        let place = match input.source {
            ReviewSource::Merged => format!("{} \u{2190} {}", input.base, input.branch),
            ReviewSource::Live => input.diff.as_ref().map_or_else(String::new, |diff| {
                plural(
                    u32::try_from(worktree_count(diff)).unwrap_or(u32::MAX),
                    "worktree",
                    "worktrees",
                )
            }),
        };
        let spoken = place.clone();
        let place = if input.diff.is_some() && !place.is_empty() {
            format!("{place} \u{b7}")
        } else {
            place
        };

        let place = div()
            .id("review-place")
            .debug_selector(|| "review-place".to_owned())
            .role(Role::Label)
            .aria_value(spoken)
            .flex_shrink(PLACE_SHRINK)
            .min_w_0()
            .mr(px(-8.))
            .overflow_hidden()
            .child(
                Label::new(place)
                    .mono()
                    .size(LabelSize::XSmall)
                    .color(Color::Faint)
                    .truncate(),
            );
        let counts = input.diff.as_ref().map(|diff| {
            let spoken = format!(
                "{}, {}",
                plural(diff.stat.additions, "addition", "additions"),
                plural(diff.stat.deletions, "deletion", "deletions")
            );

            counts(diff.stat.additions, diff.stat.deletions, LabelSize::XSmall)
                .id("review-counts")
                .debug_selector(|| "review-counts".to_owned())
                .role(Role::Label)
                .aria_value(spoken)
        });

        (place, counts)
    }

    fn body_area(
        &self,
        input: &ReviewInput,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let area = div()
            .relative()
            .overflow_hidden()
            .flex_1()
            .min_h_0()
            .bg(colors.term);

        let message = match (&input.diff, self.shown.is_empty()) {
            (None, _) => Some("Loading changes"),
            (Some(_), true) => Some("No changes"),
            (Some(_), false) => None,
        };

        if let Some(message) = message {
            return area
                .child(self.empty_body(message, colors))
                .into_any_element();
        }

        let rows = list(
            self.body_list.clone(),
            cx.processor(|this, index: usize, window, cx| this.body_row(index, window, cx)),
        )
        .size_full();

        let sticky = self.sticky_header().and_then(|(file, push)| {
            let diff = Rc::clone(self.diff()?);
            let header = self.card_header(file, &diff, true, colors, cx);

            Some(
                div()
                    .id("review-sticky-header")
                    .debug_selector(|| "review-sticky-header".to_owned())
                    .absolute()
                    .top(push)
                    .left_0()
                    .right_0()
                    .px(px(CARD_GAP))
                    .child(
                        v_flex()
                            .bg(colors.panel)
                            .border_l_1()
                            .border_r_1()
                            .border_color(colors.line)
                            .child(header),
                    ),
            )
        });

        area.child(self.diff_body(colors, cx).size_full().child(rows))
            .children(sticky)
            .child(Scrollbar::vertical(
                "review-body-scrollbar",
                "Changes",
                self.body_list.clone(),
            ))
            .into_any_element()
    }

    /// The file whose header sticks to the top of the body, and how far (zero or negative)
    /// the header of the next card has pushed it up. `None` while the header of the first
    /// file in view is itself in view.
    fn sticky_header(&self) -> Option<(usize, gpui::Pixels)> {
        let top = self.body_list.logical_scroll_top();
        let file = self.body.rows.get(top.item_ix)?.file()?;
        let header = (*self.body.headers.get(file)?)?;

        // The header row itself, partly scrolled off, is replaced by the sticky one so it
        // never jumps.
        if top.item_ix < header || (top.item_ix == header && top.offset_in_item == px(0.)) {
            return None;
        }

        let range = self.body.range_of(file)?;
        let viewport_top = self.body_list.viewport_bounds().top();
        let push = self
            .body_list
            .bounds_for_item(range.end)
            .map(|next| (next.top() - viewport_top - px(CARD_HEADER + 1.)).min(px(0.)))
            .unwrap_or_default();

        Some((file, push))
    }

    /// Scrolls a row into view. A row at the top edge would sit under the sticky header,
    /// so it moves down by the header's height.
    fn reveal_row(&self, row: usize) {
        self.body_list.scroll_to_reveal_item(row);

        let top = self.body_list.logical_scroll_top();
        let at_top = top.item_ix == row && top.offset_in_item == px(0.);
        let in_card = self
            .body
            .rows
            .get(row)
            .is_some_and(|row| !matches!(row, Row::Header { .. } | Row::End));

        if at_top && in_card {
            self.body_list.scroll_by(-px(CARD_HEADER + 1.));
        }
    }

    /// The diff as a list: a screen reader reads the number of lines and the one with
    /// the cursor.
    fn diff_body(&self, colors: &ThemeColors, cx: &mut Context<Self>) -> Stateful<Div> {
        let accent = colors.accent;

        accessible(div().id("review-body"), Role::List, "Diff")
            .key_context(REVIEW_BODY_CONTEXT)
            .track_focus(&self.body_focus)
            .focus_visible(move |style| focus_ring(style, accent))
            .on_action(cx.listener(|this, _: &PreviousLine, _, cx| this.move_cursor(-1, cx)))
            .on_action(cx.listener(|this, _: &NextLine, _, cx| this.move_cursor(1, cx)))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if let Some(side) = comments::side_of_key(&event.keystroke) {
                    this.switch_side(side, cx);
                    cx.stop_propagation();
                }
            }))
    }

    /// The message that stands in for the diff. It holds the body's focus, so the keyboard
    /// has a drawn target while the diff loads or is empty.
    fn empty_body(&self, message: &'static str, colors: &ThemeColors) -> Stateful<Div> {
        let accent = colors.accent;

        // The status inside speaks the message, so the group needs no label of its own.
        centered(message)
            .id("review-body")
            .debug_selector(|| "review-empty".to_owned())
            .role(Role::Group)
            .track_focus(&self.body_focus)
            .focus_visible(move |style| focus_ring(style, accent))
    }

    /// The line cursor, while the diff holds focus. Its ring goes away with the focus.
    fn shown_cursor(&self, window: &Window, cx: &App) -> Option<LinePos> {
        self.cursor
            .as_ref()
            .filter(|_| self.body_focus.contains_focused(window, cx))
            .map(|cursor| cursor.pos)
    }

    fn body_row(&mut self, index: usize, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let body = Rc::clone(&self.body);
        let Some(row) = body.rows.get(index).copied() else {
            return div().into_any_element();
        };
        let colors = cx.theme().colors().clone();

        if row == Row::End {
            return div().h(px(CARD_GAP)).into_any_element();
        }

        let first = row.starts_card();
        let last = body.rows.get(index + 1).is_none_or(|next| next.ends_card());
        let Some(diff) = self.diff().cloned() else {
            return div().into_any_element();
        };

        let code = match row {
            Row::Line { file, .. } | Row::Pair { file, .. } => self.colors_of(file as usize, cx),
            _ => None,
        };

        let cursor = self.shown_cursor(window, cx);
        let view = cx.entity();
        let line_ctx = |file: u32, hunk: u32, line: u32| LineCtx {
            view: view.clone(),
            file,
            hunk,
            line,
            cursor: cursor
                .filter(|at| at.file == file && at.hunk == hunk && at.line == line)
                .map(|at| at.side),
            code: code.clone(),
        };

        let content = match row {
            Row::Header { file } => self.card_header(file as usize, &diff, !last, &colors, cx),
            Row::Hunk { file, hunk } => hunk_row(index, &diff, file, hunk, &colors),
            Row::Line {
                file,
                hunk,
                line,
                old,
                new,
            } => {
                let data = hunk_line(&diff, file, hunk, line);
                unified_line(
                    index,
                    data,
                    (old, new),
                    &colors,
                    &line_ctx(file, hunk, line),
                )
            }
            Row::Pair {
                file,
                hunk,
                left,
                right,
            } => {
                let ctx = line_ctx(file, hunk, left.or(right).map_or(0, |side| side.line));
                let right_ctx = line_ctx(file, hunk, right.or(left).map_or(0, |side| side.line));

                split_line(
                    index,
                    &diff,
                    (file, hunk),
                    ((left, &ctx), (right, &right_ctx)),
                    &colors,
                )
                .into_any_element()
            }
            Row::Note { note, .. } => note_row(index, note, &colors),
            Row::Thread { thread, .. } => self.thread_row(thread as usize, index, &colors, cx),
            Row::Composer { .. } => self.composer_row(&colors, cx),
            Row::End => div().into_any_element(),
        };

        card_slot(first, last, content, &colors)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one flat element tree reads best in one place"
    )]
    fn card_header(
        &self,
        file: usize,
        diff: &TaskDiff,
        open: bool,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (Some(task), Some(info), Some(data), Some(input)) = (
            self.task(),
            self.infos.get(file),
            diff.files.get(file),
            self.input.as_ref(),
        ) else {
            return div().into_any_element();
        };
        let viewed = self.is_viewed(task, file);
        let agent = self.agent_of(data);
        let view = cx.entity();
        let toggle_view = view.clone();
        let folded = is_folded(data, &input.loads);
        let load = input.loads.get(&info.key);
        let fold = data.fold.map(fold_label);
        let comments = self.open_counts.get(file).copied().unwrap_or(0);
        let other = self.story_other_reason(&info.path, diff.source);
        let not_in_story = self.story_not_in_story(&info.path, diff.source);

        let summary = header_label(
            &info.path,
            data,
            agent.as_ref().map(|agent| agent.name.as_ref()),
            comments,
            fold,
        );

        let tag = match data.change {
            FileChange::Added => Some(("Added", Color::Ok, colors.ok_bg)),
            FileChange::Deleted => Some(("Deleted", Color::Del, colors.del_bg)),
            FileChange::Modified => None,
        };

        let mode = data
            .mode_change
            .map(|(old, new)| format!("{old:o} \u{2192} {new:o}"));

        let loading = matches!(load, Some(FileLoad::Loading));
        let error = match load {
            Some(FileLoad::Failed(message)) => Some(message.clone()),
            _ => None,
        };
        let show = folded.then(|| {
            let workspace = self.workspace.clone();
            let show_view = view.clone();
            let (worktree, path) = (data.worktree.clone(), data.path.clone());

            Button::new(
                ("review-show-diff", file),
                if loading { "Loading" } else { "Show diff" },
            )
            .accessible_label(if loading {
                format!("Loading, {}", info.name)
            } else {
                format!("Show diff, {}", info.name)
            })
            .debug_selector(|| format!("review-show-diff-{file}"))
            .disabled(loading)
            .on_click(move |event, window, cx| {
                let (worktree, path) = (worktree.clone(), path.clone());

                if matches!(event, ClickEvent::Keyboard(_)) {
                    show_view.update(cx, |this, cx| this.stay_on_file(file, window, cx));
                }

                update_workspace(&workspace, cx, |workspace, cx| {
                    workspace.show_file_diff(worktree, path, cx);
                });
            })
        });

        h_flex()
            .id(("review-file", file))
            .role(Role::Group)
            .aria_label(summary)
            .h(px(CARD_HEADER))
            .gap(px(10.))
            .px(px(12.))
            .when(open, |header| header.border_b_1().border_color(colors.line))
            .child(if folded {
                div().w(px(24.)).flex_none().into_any_element()
            } else {
                IconButton::new(
                    ("review-toggle", file),
                    if open {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    },
                    format!(
                        "{}, {}",
                        if open { "Collapse" } else { "Expand" },
                        info.name
                    ),
                )
                .color(Color::Muted)
                .on_click(move |_, _, cx| {
                    view.update(cx, |this, cx| this.toggle_collapsed(file, cx));
                })
                .into_any_element()
            })
            .child(
                h_flex()
                    .min_w_0()
                    .child(
                        Label::new(info.folder.clone())
                            .mono()
                            .size(LabelSize::Small)
                            .color(Color::Faint)
                            .truncate(),
                    )
                    .child(
                        div()
                            .flex_none()
                            .child(Label::new(info.name.clone()).mono().size(LabelSize::Small)),
                    ),
            )
            .child(counts(data.additions, data.deletions, LabelSize::XSmall))
            .children(fold.map(|fold| {
                div()
                    .id(("review-fold", file))
                    .debug_selector(|| format!("review-fold-{file}"))
                    .child(Tag::new(fold))
            }))
            .children(tag.map(|(text, color, background)| {
                div()
                    .flex_none()
                    .px(px(6.))
                    .py(px(1.))
                    .rounded(px(5.))
                    .bg(background)
                    .child(
                        Label::new(text)
                            .size(LabelSize::XSmall)
                            .weight(FontWeight::MEDIUM)
                            .color(color),
                    )
            }))
            .children(mode.map(|mode| {
                div()
                    .id(("review-mode", file))
                    .debug_selector(|| format!("review-mode-{file}"))
                    .role(Role::Label)
                    .aria_label(format!("File mode {mode}"))
                    .flex_none()
                    .px(px(6.))
                    .py(px(1.))
                    .rounded(px(5.))
                    .bg(colors.soft)
                    .child(
                        Label::new(mode)
                            .mono()
                            .size(LabelSize::XSmall)
                            .color(Color::Faint),
                    )
            }))
            .when(folded && comments > 0, |header| {
                header.child(
                    div()
                        .id(("review-folded-comments", file))
                        .debug_selector(|| format!("review-folded-comments-{file}"))
                        .child(
                            Tag::new(plural(comments, "comment", "comments")).tone(TagTone::Warn),
                        ),
                )
            })
            .children(other.map(|reason| {
                div()
                    .id(("review-other", file))
                    .debug_selector(|| format!("review-other-{file}"))
                    .child(Tag::new(reason))
            }))
            .when(not_in_story, |header| {
                header.child(
                    div()
                        .id(("review-not-in-story", file))
                        .debug_selector(|| format!("review-not-in-story-{file}"))
                        .child(Tag::new("Not in story").tone(TagTone::Warn)),
                )
            })
            .child(div().flex_1())
            .children(error.map(|message| {
                div()
                    .debug_selector(|| format!("review-load-error-{file}"))
                    .max_w(px(260.))
                    .min_w_0()
                    .child(error_alert(("review-load-error", file), message))
            }))
            .children(show)
            .children(agent.map(|agent| {
                h_flex()
                    .flex_none()
                    .gap(px(6.))
                    .child(Icon::new(kind_icon(agent.kind)).size(IconSize::Medium))
                    .child(
                        Label::new(agent.name.clone())
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
            }))
            .child(
                div()
                    .flex_none()
                    .debug_selector(|| format!("review-viewed-{file}"))
                    .child(
                        Checkbox::new(("review-viewed", file), format!("Viewed, {}", info.name))
                            .display_label("Viewed")
                            .toggle_state(viewed)
                            .on_toggle(move |_, _, cx| {
                                toggle_view.update(cx, |this, cx| this.toggle_viewed(file, cx));
                            }),
                    ),
            )
            .into_any_element()
    }

    fn agent_of(&self, file: &FileDiff) -> Option<AgentLabel> {
        let id = file.agent?;
        let input = self.input.as_ref()?;

        input.agents.iter().find(|agent| agent.id == id).cloned()
    }
}

/// One row of a card: the card's border, and its rounded ends on the first and last row.
fn card_slot(first: bool, last: bool, content: AnyElement, colors: &ThemeColors) -> AnyElement {
    let card = v_flex()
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
        .child(content);

    div()
        .px(px(CARD_GAP))
        .when(first, |slot| slot.pt(px(CARD_GAP)))
        .child(card)
        .into_any_element()
}

fn code_text() -> Div {
    div()
        .font_family(MONO_FONT)
        .text_size(px(12.))
        .line_height(px(LINE_HEIGHT))
}

fn hunk_line(diff: &TaskDiff, file: u32, hunk: u32, line: u32) -> Option<&DiffLine> {
    diff.files
        .get(file as usize)?
        .hunks
        .get(hunk as usize)?
        .lines
        .get(line as usize)
}

fn hunk_row(
    index: usize,
    diff: &TaskDiff,
    file: u32,
    hunk: u32,
    colors: &ThemeColors,
) -> AnyElement {
    let Some(data) = diff
        .files
        .get(file as usize)
        .and_then(|file| file.hunks.get(hunk as usize))
    else {
        return div().into_any_element();
    };
    let text = format!(
        "@@ -{},{} +{},{} @@ {}",
        data.old_start, data.old_lines, data.new_start, data.new_lines, data.section
    );

    code_text()
        .id(("review-hunk", index))
        .px(px(12.))
        .bg(colors.soft)
        .text_color(colors.faint)
        .whitespace_nowrap()
        .overflow_hidden()
        .child(hunk_text(index, text))
        .into_any_element()
}

/// The hunk header, which is also in the accessibility tree.
fn hunk_text(index: usize, text: String) -> gpui::Text {
    gpui::Text::new(("review-hunk-text", index).into(), text.into())
}

fn note_message(note: Note) -> String {
    match note {
        Note::Binary => "Binary file".to_owned(),
        Note::Empty => "Empty file".to_owned(),
        Note::TooLarge => "Too large to show".to_owned(),
        Note::Truncated(0) => "More lines not shown".to_owned(),
        Note::Truncated(count) => format!("{} lines not shown", thousands(count)),
    }
}

fn note_label(index: usize, note: Note) -> Label {
    Label::new(note_message(note))
        .size(LabelSize::Small)
        .color(Color::Faint)
        .accessible(("review-note-text", index))
}

fn note_row(index: usize, note: Note, colors: &ThemeColors) -> AnyElement {
    h_flex()
        .id(("review-note", index))
        .h(px(30.))
        .px(px(12.))
        .text_color(colors.faint)
        .child(note_label(index, note))
        .into_any_element()
}

/// Four spaces for a tab, so the text column lines up.
fn display_text(text: &str) -> SharedString {
    if text.contains('\t') {
        text.replace('\t', "    ").into()
    } else {
        text.to_owned().into()
    }
}

fn line_text(line: &DiffLine) -> SharedString {
    if line.kind == DiffLineKind::NoNewline {
        NO_NEWLINE.into()
    } else {
        display_text(&line.text)
    }
}

/// The text color, the tint and the sign of a line kind.
fn line_style(
    kind: DiffLineKind,
    colors: &ThemeColors,
) -> (gpui::Hsla, Option<gpui::Hsla>, &'static str) {
    match kind {
        DiffLineKind::Context => (colors.fg, None, " "),
        DiffLineKind::Added => (colors.add, Some(colors.add_bg), "+"),
        DiffLineKind::Deleted => (colors.del, Some(colors.del_bg), "\u{2212}"),
        DiffLineKind::NoNewline => (colors.faint, None, ""),
    }
}

fn number_cell(number: u32, right_padding: f32, colors: &ThemeColors) -> Div {
    div()
        .w(px(NUMBER_WIDTH))
        .flex_none()
        .text_right()
        .pr(px(right_padding))
        .text_color(colors.faint)
        .child(if number == 0 {
            SharedString::default()
        } else {
            number.to_string().into()
        })
}

/// What a screen reader says for a line: "Line 85, added, let cell = …".
fn line_label(kind: DiffLineKind, number: u32, text: &str) -> String {
    match kind_word(kind) {
        Some(word) => format!("Line {number}, {word}, {text}"),
        None => NO_NEWLINE.to_owned(),
    }
}

fn kind_word(kind: DiffLineKind) -> Option<&'static str> {
    match kind {
        DiffLineKind::Context => Some("unchanged"),
        DiffLineKind::Added => Some("added"),
        DiffLineKind::Deleted => Some("deleted"),
        DiffLineKind::NoNewline => None,
    }
}

/// What a line row needs to take part in comments.
struct LineCtx {
    view: Entity<ReviewView>,
    file: u32,
    hunk: u32,
    line: u32,
    /// The side the line cursor sits on, when it sits on this line.
    cursor: Option<DiffSide>,
    /// The syntax colors of the file, once they are ready.
    code: Option<Arc<FileHighlights>>,
}

/// The text of a line with syntax colors, when the colors of its file are ready and the
/// line is the one they were made for.
fn colored_text(
    line: &DiffLine,
    side: DiffSide,
    number: u32,
    code: Option<&FileHighlights>,
    colors: &ThemeColors,
) -> Option<StyledText> {
    if line.kind == DiffLineKind::NoNewline {
        return None;
    }

    let ranges = code?.line(side, number, &line.text, colors)?;

    Some(StyledText::new(line_text(line)).with_highlights(ranges))
}

/// The text of a line, colored when it can be, and the color of the text between tokens.
/// A colored added or deleted line is plain text on its tint, as on GitHub.
fn code_child(
    line: &DiffLine,
    side: DiffSide,
    number: u32,
    ctx: &LineCtx,
    (text_color, colors): (gpui::Hsla, &ThemeColors),
) -> (gpui::Hsla, AnyElement) {
    match colored_text(line, side, number, ctx.code.as_deref(), colors) {
        Some(text) => (colors.fg, text.into_any_element()),
        None => (text_color, line_text(line).into_any_element()),
    }
}

impl LineCtx {
    fn pos(&self, side: DiffSide) -> LinePos {
        LinePos {
            file: self.file,
            hunk: self.hunk,
            line: self.line,
            side,
        }
    }
}

/// Paints the line cursor: a ring inside the row.
fn cursor_ring<E: Styled>(mut element: E, colors: &ThemeColors) -> E {
    element
        .style()
        .refine(&focus_ring(StyleRefinement::default(), colors.accent));

    element
}

fn side_word(side: DiffSide) -> &'static str {
    match side {
        DiffSide::Old => "old",
        DiffSide::New => "new",
    }
}

fn select_label(side: DiffSide, number: u32) -> String {
    format!("Select {} line {number}", side_word(side))
}

fn comment_label(side: DiffSide, number: u32) -> String {
    format!("Comment on {} line {number}", side_word(side))
}

/// A line number that runs `on_pick` when clicked.
fn pick_cell(
    id: (&'static str, usize),
    cell: Div,
    label: String,
    on_pick: impl Fn(&mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    cell.id(id)
        .debug_selector(move || format!("{}-{}", id.0, id.1))
        .role(Role::Button)
        .aria_label(label)
        .cursor_pointer()
        .on_click(move |_, window, cx| on_pick(window, cx))
}

/// The **+** in a line's gutter: it shows while the row is hovered, at the right edge of
/// the gutter, which is `gutter` wide.
fn add_button(
    id: (&'static str, usize),
    label: String,
    group: &SharedString,
    gutter: f32,
    on_add: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    div()
        .absolute()
        .top_0()
        .left(px(gutter - ADD_BUTTON_INSET))
        .h(px(LINE_HEIGHT))
        .flex()
        .items_center()
        .child(
            IconButton::new(id, IconName::Plus, label)
                .size(IconButtonSize::XSmall)
                .style(IconButtonStyle::Filled)
                .debug_selector(move || format!("{}-{}", id.0, id.1))
                .reveal_with_group(group.clone())
                .skip_tab_stop()
                .on_click(move |_, window, cx| on_add(window, cx)),
        )
        .into_any_element()
}

impl LineCtx {
    /// A line number of Files that moves the line cursor to its line when clicked.
    fn pick(
        &self,
        id: (&'static str, usize),
        number: u32,
        right_padding: f32,
        colors: &ThemeColors,
        side: DiffSide,
    ) -> Stateful<Div> {
        let (view, pos) = (self.view.clone(), self.pos(side));

        pick_cell(
            id,
            number_cell(number, right_padding, colors),
            select_label(side, number),
            move |window, cx| {
                let handle = view.read(cx).body_focus.clone();

                window.focus(&handle, cx);
                view.update(cx, |this, cx| this.set_cursor(pos, cx));
            },
        )
    }

    /// The **+** of a line of Files.
    fn add(
        &self,
        id: (&'static str, usize),
        side: DiffSide,
        number: u32,
        group: &SharedString,
        gutter: f32,
    ) -> AnyElement {
        let (view, pos) = (self.view.clone(), self.pos(side));

        add_button(
            id,
            comment_label(side, number),
            group,
            gutter,
            move |_, cx| view.update(cx, |this, cx| this.open_composer(pos, cx)),
        )
    }
}

fn unified_line(
    index: usize,
    line: Option<&DiffLine>,
    numbers: (u32, u32),
    colors: &ThemeColors,
    ctx: &LineCtx,
) -> AnyElement {
    match unified_row(index, line, numbers, colors, ctx) {
        Some(row) if ctx.cursor.is_some() => cursor_ring(row, colors).into_any_element(),
        Some(row) => row.into_any_element(),
        None => div().into_any_element(),
    }
}

/// A unified line without the cursor ring. The cursor line is the selected one, and the
/// body's active descendant, so a screen reader follows the cursor.
fn unified_row(
    index: usize,
    line: Option<&DiffLine>,
    (old, new): (u32, u32),
    colors: &ThemeColors,
    ctx: &LineCtx,
) -> Option<Stateful<Div>> {
    let line = line?;
    let (text_color, tint, sign) = line_style(line.kind, colors);
    let number = if line.kind == DiffLineKind::Deleted {
        old
    } else {
        new
    };
    let commentable = line.kind != DiffLineKind::NoNewline;
    let group: SharedString = format!("review-line-{index}").into();
    let side = if line.kind == DiffLineKind::Deleted {
        DiffSide::Old
    } else {
        DiffSide::New
    };
    let (code_color, code) = code_child(line, side, number, ctx, (text_color, colors));

    let old_cell = if commentable && old > 0 {
        ctx.pick(("review-old", index), old, 6., colors, DiffSide::Old)
            .into_any_element()
    } else {
        number_cell(old, 6., colors).into_any_element()
    };
    let new_cell = if commentable && new > 0 {
        ctx.pick(("review-new", index), new, 10., colors, DiffSide::New)
            .into_any_element()
    } else {
        number_cell(new, 10., colors).into_any_element()
    };

    let row = code_text()
        .id(("review-line", index))
        .role(Role::ListItem)
        .aria_label(line_label(line.kind, number, &line.text))
        .aria_selected(ctx.cursor.is_some())
        .when(
            ctx.cursor.is_some(),
            StatefulInteractiveElement::aria_active_descendant,
        )
        .group(group.clone())
        .relative()
        .flex()
        .items_start()
        .w_full()
        .min_h(px(LINE_HEIGHT))
        .when_some(tint, Styled::bg)
        .child(old_cell)
        .child(new_cell)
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
                .child(code),
        )
        .when(commentable, |row| {
            row.child(ctx.add(
                ("review-add", index),
                side,
                number,
                &group,
                NUMBER_WIDTH * 2.,
            ))
        });

    Some(row)
}

type Half<'a> = (Option<Side>, &'a LineCtx);

/// What a screen reader says for a split row, and whether the cursor sits in it. The
/// cursor half is named like a unified line, else both halves are read.
fn pair_label(
    diff: &TaskDiff,
    (file, hunk): (u32, u32),
    (left, right): (Half<'_>, Half<'_>),
) -> (String, bool) {
    let describe = |side: Option<Side>, word: &str| {
        side.and_then(|side| {
            hunk_line(diff, file, hunk, side.line).map(|line| match kind_word(line.kind) {
                Some(kind) => format!("{word} {}, {kind}: {}", side.number, line.text),
                None => format!("{word}: {NO_NEWLINE}"),
            })
        })
    };

    let cursor_half = if left.0.is_some() && left.1.cursor == Some(DiffSide::Old) {
        left.0
    } else if right.0.is_some() && right.1.cursor == Some(DiffSide::New) {
        right.0
    } else {
        None
    };
    let cursor_label = cursor_half.and_then(|side| {
        hunk_line(diff, file, hunk, side.line)
            .map(|line| line_label(line.kind, side.number, &line.text))
    });

    match cursor_label {
        Some(label) => (label, true),
        None => (
            [describe(left.0, "Old line"), describe(right.0, "New line")]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join("; "),
            false,
        ),
    }
}

fn split_line(
    index: usize,
    diff: &TaskDiff,
    (file, hunk): (u32, u32),
    (left, right): (Half<'_>, Half<'_>),
    colors: &ThemeColors,
) -> Stateful<Div> {
    let half = |(side, ctx): Half<'_>, position: usize| {
        let line = side.and_then(|side| hunk_line(diff, file, hunk, side.line));
        let number = side.map_or(0, |side| side.number);
        let diff_side = if position == 0 {
            DiffSide::Old
        } else {
            DiffSide::New
        };

        match line {
            Some(line) => {
                let (text_color, tint, sign) = line_style(line.kind, colors);
                let commentable = line.kind != DiffLineKind::NoNewline;
                let group: SharedString = format!("review-half-{index}-{position}").into();
                let (code_color, code) =
                    code_child(line, diff_side, number, ctx, (text_color, colors));
                let cell = if commentable {
                    ctx.pick(
                        ("review-pick", index * 2 + position),
                        number,
                        6.,
                        colors,
                        diff_side,
                    )
                    .into_any_element()
                } else {
                    number_cell(number, 6., colors).into_any_element()
                };

                let half = div()
                    .group(group.clone())
                    .relative()
                    .flex()
                    .items_start()
                    .flex_1()
                    .min_w_0()
                    .min_h(px(LINE_HEIGHT))
                    .when(position == 0, |half| {
                        half.border_r_1().border_color(colors.line)
                    })
                    .when_some(tint, Styled::bg)
                    .child(cell)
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
                            .child(code),
                    )
                    .when(commentable, |half| {
                        half.child(ctx.add(
                            (
                                if position == 0 {
                                    "review-add-old"
                                } else {
                                    "review-add-new"
                                },
                                index,
                            ),
                            diff_side,
                            number,
                            &group,
                            NUMBER_WIDTH,
                        ))
                    });

                if ctx.cursor == Some(diff_side) {
                    cursor_ring(half, colors).into_any_element()
                } else {
                    half.into_any_element()
                }
            }
            None => div()
                .flex_1()
                .min_w_0()
                .min_h(px(LINE_HEIGHT))
                .bg(colors.raised)
                .when(position == 0, |half| {
                    half.border_r_1().border_color(colors.line)
                })
                .into_any_element(),
        }
    };

    let (label, selected) = pair_label(diff, (file, hunk), (left, right));

    code_text()
        .id(("review-pair", index))
        .role(Role::ListItem)
        .aria_label(label)
        .aria_selected(selected)
        .when(selected, StatefulInteractiveElement::aria_active_descendant)
        .flex()
        .w_full()
        .child(half(left, 0))
        .child(half(right, 1))
}

impl Workspace {
    /// The source Review shows for a tab: the user's choice, else Live while a worker
    /// works and Merged when none does.
    pub(crate) fn review_source(&self, task: TaskId) -> ReviewSource {
        self.review_sources.get(&task).copied().unwrap_or_else(|| {
            if self.data.working_workers(task) > 0 {
                ReviewSource::Live
            } else {
                ReviewSource::Merged
            }
        })
    }

    pub(crate) fn set_review_source(&mut self, source: ReviewSource, cx: &mut Context<Self>) {
        self.review_sources.insert(self.active_task, source);
        self.review_error = None;
        cx.notify();
    }

    /// Reads the marks the daemon stored for a task, until a read works. A save waits for
    /// it, so it never replaces stored marks that the app has not seen yet.
    fn load_review_marks_if_needed(
        &mut self,
        task: TaskId,
        id: swarm_protocol::TaskId,
        cx: &mut Context<Self>,
    ) {
        let Some(client) = self.daemon.clone().filter(Client::is_connected) else {
            return;
        };
        if !self.marks_sync.asked.insert(id) {
            return;
        }

        let reading = cx.background_spawn(async move { client.review_marks(id) });

        cx.spawn(async move |this, cx| {
            let result = reading.await;
            let updated = this.update(cx, |workspace, cx| match result {
                Ok(marks) => {
                    workspace
                        .review
                        .update(cx, |review, cx| review.load_marks(task, marks, cx));
                    workspace.marks_sync.loaded.insert(id);

                    if workspace.marks_sync.unsent.remove(&id) {
                        workspace.save_review_marks(task, cx);
                    }
                }
                Err(error) => {
                    log::debug!("cannot read the review marks: {error}");
                    workspace.marks_sync.asked.remove(&id);
                }
            });

            if let Err(error) = updated {
                log::debug!("the window closed before the review marks came: {error}");
            }
        })
        .detach();
    }

    /// Sends the viewed and folded marks of a task to the daemon. One save runs per task;
    /// marks that change meanwhile go in the next.
    pub(crate) fn save_review_marks(&mut self, task: TaskId, cx: &mut Context<Self>) {
        let Some(id) = self.data.diff_id(task) else {
            return;
        };
        // Marks that cannot go out wait for the next read, which merges them with the
        // stored ones.
        let Some(client) = self.daemon.clone().filter(Client::is_connected) else {
            self.marks_sync.unsent.insert(id);
            self.marks_sync.loaded.remove(&id);
            self.marks_sync.asked.remove(&id);

            return;
        };
        if !self.marks_sync.loaded.contains(&id) {
            self.marks_sync.unsent.insert(id);

            return;
        }

        if let Some(changed) = self.marks_sync.saving.get_mut(&id) {
            *changed = true;

            return;
        }
        self.marks_sync.saving.insert(id, false);

        let marks = self.review.read(cx).marks_of(task);
        let saving = cx.background_spawn(async move { client.set_review_marks(id, marks) });

        cx.spawn(async move |this, cx| {
            let result = saving.await;
            let updated = this.update(cx, |workspace, cx| {
                if let Err(error) = result {
                    log::warn!("cannot save the review marks: {error}");
                }

                if workspace.marks_sync.saving.remove(&id).unwrap_or(false) {
                    workspace.save_review_marks(task, cx);
                }
            });

            if let Err(error) = updated {
                log::debug!("the window closed before the review marks were saved: {error}");
            }
        })
        .detach();
    }

    /// Removes the agent filter that View diff set.
    pub(crate) fn clear_review_agent(&mut self, cx: &mut Context<Self>) {
        self.review_agent = None;
        cx.notify();
    }

    /// Reads the story of a task, once until it changes. A failed read waits for a change
    /// of the story, a new connection, or Review opening again.
    fn load_story_if_needed(&mut self, id: swarm_protocol::TaskId, cx: &mut Context<Self>) {
        let Some(client) = self.daemon.clone().filter(Client::is_connected) else {
            return;
        };
        if self.story_sync.failed.contains(&id) || !self.story_sync.asked.insert(id) {
            return;
        }

        let reading = cx.background_spawn(async move { client.task_story(id) });

        cx.spawn(async move |this, cx| {
            let result = reading.await;
            let updated = this.update(cx, |workspace, cx| {
                match result {
                    Ok(story) => {
                        workspace.story_sync.loaded.insert(id);
                        let pending = workspace.story_sync.pending(id);

                        if workspace.data.store_story(id, story, &pending) {
                            cx.notify();
                        }
                    }
                    Err(error) => {
                        log::debug!("cannot read the review story: {error}");
                        workspace.story_sync.asked.remove(&id);
                        workspace.story_sync.failed.insert(id);
                        cx.notify();
                    }
                }

                if workspace.story_sync.again.remove(&id) {
                    workspace.reload_story(id, cx);
                }
            });

            if let Err(error) = updated {
                log::debug!("the window closed before the review story came: {error}");
            }
        })
        .detach();
    }

    fn reload_story(&mut self, id: swarm_protocol::TaskId, cx: &mut Context<Self>) {
        self.story_sync.asked.remove(&id);
        self.story_sync.loaded.remove(&id);
        self.load_story_if_needed(id, cx);
    }

    /// A worker posted a story: reads it again when the app has read it, or is reading it.
    pub(crate) fn story_changed(&mut self, id: swarm_protocol::TaskId, cx: &mut Context<Self>) {
        self.story_sync.failed.remove(&id);
        self.forget_comment_listing();

        if self.story_sync.changed(id) {
            self.reload_story(id, cx);
        }

        cx.notify();
    }

    /// The Merged diff of a task changed to `head`. The daemon maps the story to the new
    /// head each time it is read, so a story read at another head is read again.
    pub(crate) fn merged_diff_changed(
        &mut self,
        id: swarm_protocol::TaskId,
        head: &str,
        cx: &mut Context<Self>,
    ) {
        let outdated = self
            .data
            .stories
            .get(&id)
            .is_some_and(|story| story.head != head);

        if outdated && self.story_sync.changed(id) {
            self.reload_story(id, cx);
        }
    }

    /// Asks the orchestrator to start the story writer for a story that is out of date.
    /// A refusal shows like the other Review errors.
    pub(crate) fn refresh_story(&mut self, task: TaskId, cx: &mut Context<Self>) {
        let Some(id) = self.data.diff_id(task) else {
            return;
        };

        if self.data.story_refreshing.contains(&task) {
            return;
        }

        self.review_error = None;

        let Some(client) = self.daemon.clone() else {
            if self.source != crate::workspace::DataSource::Sample {
                self.review_error = Some((task, "Not connected".into()));
            }

            cx.notify();
            return;
        };

        self.data.story_refreshing.insert(task);
        cx.notify();

        let refreshing = cx.background_spawn(async move { client.refresh_story(id) });

        cx.spawn(async move |this, cx| {
            let result = refreshing.await;
            let updated = this.update(cx, |workspace, cx| {
                if let Err(error) = result {
                    workspace.data.story_refreshing.remove(&task);
                    log::warn!("cannot refresh the story: {error}");
                    workspace.review_error = Some((task, refusal(&error)));
                }

                cx.notify();
            });

            if let Err(error) = updated {
                log::debug!("the window closed before the story refresh answered: {error}");
            }
        })
        .detach();
    }

    /// Sets or clears the reviewed check of a story step. The story changes at once.
    pub(crate) fn set_story_mark(
        &mut self,
        task: TaskId,
        step: String,
        digest: u64,
        reviewed: bool,
        cx: &mut Context<Self>,
    ) {
        let mark = PendingMark {
            step,
            digest,
            reviewed,
        };

        self.change_story(task, mark.into(), cx);
    }

    /// Marks a story finding as not an issue, or takes the mark back. The story changes
    /// at once.
    pub(crate) fn set_finding_dismissed(
        &mut self,
        task: TaskId,
        finding: String,
        dismissed: bool,
        cx: &mut Context<Self>,
    ) {
        let dismissal = PendingDismissal { finding, dismissed };

        self.change_story(task, dismissal.into(), cx);
    }

    /// Shows a change of the story at once and saves it. One save runs per task; a change
    /// made meanwhile goes after it. A failure reads the story again.
    fn change_story(&mut self, task: TaskId, save: PendingSave, cx: &mut Context<Self>) {
        let Some(id) = self.data.diff_id(task) else {
            return;
        };
        let connected = self.daemon.as_ref().is_some_and(Client::is_connected);
        let sample = self.source == crate::workspace::DataSource::Sample;
        // Without a daemon the screen would show a change nobody stores.
        if !connected && !sample {
            return;
        }
        if !self.data.change_story(id, &save) {
            return;
        }
        cx.notify();

        if !connected {
            return;
        }

        self.story_sync.queue(id, save);
        self.save_next_story_change(id, cx);
    }

    /// Sends the next wanted change of a task, unless a save is running.
    fn save_next_story_change(&mut self, id: swarm_protocol::TaskId, cx: &mut Context<Self>) {
        let Some(client) = self.daemon.clone().filter(Client::is_connected) else {
            self.story_sync.end_save(id, true);
            return;
        };
        let Some(save) = self.story_sync.begin_save(id) else {
            return;
        };

        // A read that is on its way may not hold this change.
        if self.story_sync.is_reading(id) {
            self.story_sync.again.insert(id);
        }

        let saving = cx.background_spawn(async move {
            match save {
                PendingSave::Mark(mark) => {
                    client.set_story_mark(id, &mark.step, mark.digest, mark.reviewed)
                }
                PendingSave::Dismissal(dismissal) => {
                    client.set_finding_dismissed(id, &dismissal.finding, dismissal.dismissed)
                }
            }
        });

        cx.spawn(async move |this, cx| {
            let result = saving.await;
            let updated = this.update(cx, |workspace, cx| {
                let failed = result.is_err();

                if let Err(error) = result {
                    log::warn!("cannot save the story change: {error}");
                }
                workspace.story_sync.end_save(id, failed);

                // A read that began during the save may not hold the change.
                if workspace.story_sync.is_reading(id) {
                    workspace.story_sync.again.insert(id);
                } else if failed {
                    workspace.reload_story(id, cx);
                }

                if !failed {
                    workspace.save_next_story_change(id, cx);
                }
            });

            if let Err(error) = updated {
                log::debug!("the window closed before the story change was saved: {error}");
            }
        })
        .detach();
    }

    /// Gives the view what it shows now. It runs after every notify of the workspace and
    /// only changed input reaches the view.
    pub(crate) fn sync_review(&mut self, cx: &mut Context<Self>) {
        if self.view != View::Review {
            return;
        }

        let task = self.active_task;
        let Some(id) = self.data.diff_id(task) else {
            self.review.update(cx, ReviewView::clear);
            return;
        };

        let source = self.review_source(task);
        self.review_sources.entry(task).or_insert(source);

        let fingerprint = self
            .data
            .diffs
            .get(&(id, source))
            .map(|diff| diff.fingerprint);
        self.list_comments_if_needed((id, source, fingerprint), cx);
        self.load_review_marks_if_needed(task, id, cx);
        if source == ReviewSource::Merged {
            self.load_story_if_needed(id, cx);
        }

        let Some(entry) = self.data.task(task) else {
            self.review.update(cx, ReviewView::clear);
            return;
        };
        let agents: Rc<[AgentLabel]> = self
            .data
            .agents_of(task)
            .map(|agent| AgentLabel {
                id: agent.protocol_id(),
                name: agent.name.clone(),
                kind: agent.kind,
            })
            .collect();
        let filter = self
            .review_agent
            .and_then(|agent| self.data.agent(agent))
            .map(|agent| AgentLabel {
                id: agent.protocol_id(),
                name: agent.name.clone(),
                kind: agent.kind,
            });
        let base = entry.daemon.as_ref().map_or_else(
            || {
                self.data
                    .project(entry.project)
                    .map(|project| project.base_branch.clone())
                    .unwrap_or_default()
            },
            |daemon| daemon.base.clone(),
        );

        let input = ReviewInput {
            task,
            source,
            diff: self.data.diffs.get(&(id, source)).cloned(),
            filter,
            agents,
            working: self.data.working_workers(task),
            base,
            branch: entry.branch.clone(),
            approved: entry.approved.filter(|_| !entry.approval_stale),
            offer: self.review_offer(task),
            approving: self.review_approving.contains(&task),
            approve_error: self
                .review_error
                .as_ref()
                .filter(|(other, _)| *other == task)
                .map(|(_, message)| message.clone()),
            jump: self.review_file.clone().map(|path| Jump {
                serial: self.review_jump_serial,
                path,
                worktree: self.review_worktree.clone(),
            }),
            comments: self.data.task_comments(task),
            loads: Rc::new(
                self.data
                    .diffs
                    .get(&(id, source))
                    .map(|diff| self.data.loaded.loads(diff))
                    .unwrap_or_default(),
            ),
            requesting: self.review_requesting.contains(&task),
            fixed_now: self.fixed_now,
            story: self
                .data
                .story(task)
                .filter(|_| source == ReviewSource::Merged),
            story_marks: self.data.story_marks(task),
            story_dismissed: self.data.story_dismissed(task),
            story_read: self.story_sync.loaded.contains(&id)
                || self.story_sync.failed.contains(&id)
                || self.data.stories.contains_key(&id),
            story_refresh: self.data.story_refresh(task),
        };

        let client = self.daemon.clone();
        self.review.update(cx, |review, cx| {
            review.set_client(client);
            review.show(input, cx);
        });
    }

    /// Approves the Merged diff the view shows.
    pub(crate) fn approve_review(&mut self, cx: &mut Context<Self>) {
        let task = self.active_task;
        let Some(id) = self.data.diff_id(task) else {
            return;
        };
        let Some(diff) = self.data.diffs.get(&(id, ReviewSource::Merged)).cloned() else {
            return;
        };
        let approved = self
            .data
            .task(task)
            .and_then(|entry| entry.approved.filter(|_| !entry.approval_stale));

        let pending = count_comments(&self.data.task_comments(task)).pending;

        if self.review_source(task) != ReviewSource::Merged
            || approved == Some(diff.fingerprint)
            || self.review_approving.contains(&task)
            || pending > 0
        {
            return;
        }

        self.review_error = None;
        let fingerprint = diff.fingerprint;

        let Some(client) = self.daemon.clone() else {
            if self.source == crate::workspace::DataSource::Sample {
                if let Some(entry) = self.data.tasks.iter_mut().find(|entry| entry.id == task) {
                    entry.approved = Some(fingerprint);
                    entry.approval_stale = false;
                }

                self.review
                    .update(cx, |review, cx| review.mark_approved(task, &diff, cx));
            } else {
                self.review_error = Some((task, "Not connected".into()));
            }

            cx.notify();
            return;
        };

        self.review_approving.insert(task);
        let approving = cx.background_spawn(async move { client.approve_task(id, fingerprint) });

        cx.spawn(async move |this, cx| {
            let result = approving.await;

            let updated = this.update(cx, |workspace, cx| {
                workspace.review_approving.remove(&task);

                match result {
                    Ok(()) => {
                        workspace
                            .review
                            .update(cx, |review, cx| review.mark_approved(task, &diff, cx));
                    }
                    Err(error) => {
                        log::warn!("cannot approve the task: {error}");
                        workspace.review_error = Some((task, refusal(&error)));
                    }
                }

                cx.notify();
            });

            if let Err(error) = updated {
                log::debug!("the window closed before the approval answered: {error}");
            }
        })
        .detach();
    }

    /// Loads the lines of a folded file of the diff Review shows. The daemon sends them
    /// once; a new diff with the same digest keeps them, see [`FakeData::store_diff`].
    ///
    /// [`FakeData::store_diff`]: crate::model::FakeData::store_diff
    pub(crate) fn show_file_diff(
        &mut self,
        worktree: PathBuf,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        let task = self.active_task;
        let Some(id) = self.data.diff_id(task) else {
            return;
        };
        let source = self.review_source(task);
        let digest = self
            .data
            .diffs
            .get(&(id, source))
            .and_then(|diff| {
                diff.files
                    .iter()
                    .find(|file| file.worktree == worktree && file.path == path)
            })
            .filter(|file| file.fold.is_some())
            .map(|file| file.digest);
        let key = (id, source, worktree, path);

        if let Some(digest) = digest
            && self.data.loaded.begin(&key, digest)
        {
            self.request_file_lines(key, cx);
            cx.notify();
        }
    }

    /// Asks for the lines of a file, and keeps the answer when it comes. The file is marked
    /// as loading first, see [`LoadedFiles::begin`].
    ///
    /// [`LoadedFiles::begin`]: crate::review_model::LoadedFiles::begin
    pub(crate) fn request_file_lines(&mut self, key: LoadKey, cx: &mut Context<Self>) {
        let Some(client) = self.daemon.clone() else {
            let answer = if self.source == crate::workspace::DataSource::Sample {
                Ok(self
                    .data
                    .diffs
                    .get(&(key.0, key.1))
                    .and_then(|diff| {
                        diff.files
                            .iter()
                            .find(|file| file.worktree == key.2 && file.path == key.3)
                    })
                    .map(sample_lines))
            } else {
                Err("Not connected".into())
            };

            let next = self.data.finish_load(&key, answer);
            self.continue_load(&key, next, cx);

            return;
        };

        let (task, source, worktree, path) = key.clone();
        let asking =
            cx.background_spawn(async move { client.file_hunks(task, source, worktree, path) });

        cx.spawn(async move |this, cx| {
            let answer = asking.await;

            let updated = this.update(cx, |workspace, cx| {
                let answer = answer.map_err(|error| {
                    log::warn!("cannot load the lines of a file: {error}");

                    refusal(&error)
                });

                let next = workspace.data.finish_load(&key, answer);
                workspace.continue_load(&key, next, cx);
                cx.notify();
            });

            if let Err(error) = updated {
                log::debug!("the window closed before the file arrived: {error}");
            }
        })
        .detach();
    }

    /// Does what an answer to a load asks for next.
    fn continue_load(&mut self, key: &LoadKey, next: AfterLoad, cx: &mut Context<Self>) {
        match next {
            AfterLoad::Nothing => {}
            AfterLoad::LoadAgain => self.request_file_lines(key.clone(), cx),
            AfterLoad::FreshDiff => self.refresh_diff(key.0, key.1, cx),
        }
    }

    /// Loads the files the user opened again when their digest changed.
    pub(crate) fn reload_changed_files(
        &mut self,
        task: swarm_protocol::TaskId,
        source: ReviewSource,
        cx: &mut Context<Self>,
    ) {
        let started = self
            .data
            .diffs
            .get(&(task, source))
            .map(|diff| self.data.loaded.begin_stale(diff))
            .unwrap_or_default();

        for key in started {
            self.request_file_lines(key, cx);
        }
    }

    /// Opens Review at a file of the Live diff, as the Changes panel does.
    pub(crate) fn open_changed_file(
        &mut self,
        worktree: PathBuf,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        self.set_view(View::Review, cx);
        self.review_sources
            .insert(self.active_task, ReviewSource::Live);
        self.request_review_file(path, Some(worktree));
        cx.notify();
    }

    /// Asks Review to scroll to a file once it shows.
    pub(crate) fn request_review_file(&mut self, path: PathBuf, worktree: Option<PathBuf>) {
        self.review_file = Some(path);
        self.review_worktree = worktree;
        self.review_jump_serial += 1;
    }
}

/// The error text cut to one short line.
pub(crate) fn short(message: &str) -> SharedString {
    const LIMIT: usize = 80;

    let line = message.lines().next().unwrap_or_default();

    if line.chars().count() <= LIMIT {
        return line.to_owned().into();
    }

    let cut: String = line.chars().take(LIMIT).collect();

    format!("{cut}\u{2026}").into()
}

#[cfg(test)]
mod tests {
    use gpui::{Entity, Modifiers, MouseButton, TestAppContext, VisualTestContext};
    use swarm_protocol::{CommentAnchor, DiffHunk, DiffLine, Fold, StoryMark, StoryView};

    use super::*;
    use crate::actions;
    use crate::live_probe::{assert_named, see_label_in};
    use crate::model::AgentId;
    use crate::review_model::{
        ComposerAt, LinePos, Note, Place, Row, count_comments, first_changed_line, sample_diff,
    };
    use swarm_protocol::{CommentEvent, CommentId, ReviewComment};

    fn setup(cx: &mut TestAppContext) -> (Entity<Workspace>, &mut VisualTestContext) {
        cx.update(|cx| {
            swarm_ui::init(cx);
            actions::bind_keys(cx);
        });

        let (workspace, cx) = cx.add_window_view(Workspace::with_sample);
        cx.run_until_parked();

        (workspace, cx)
    }

    fn redraw(cx: &mut VisualTestContext) {
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
    }

    fn open_review(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Entity<ReviewView> {
        workspace.update(cx, |workspace, cx| workspace.set_view(View::Review, cx));
        redraw(cx);

        workspace.read_with(cx, |workspace, _| workspace.review.clone())
    }

    fn click(selector: &'static str, cx: &mut VisualTestContext) {
        let center = cx.debug_bounds(selector).map(|bounds| bounds.center());

        assert!(center.is_some(), "{selector} is not on screen");
        if let Some(center) = center {
            cx.simulate_click(center, Modifiers::none());
        }
        redraw(cx);
    }

    fn agent_named(workspace: &Entity<Workspace>, name: &str, cx: &VisualTestContext) -> AgentId {
        workspace.read_with(cx, |workspace, _| {
            workspace
                .data
                .agents
                .iter()
                .find(|agent| agent.name == name)
                .map_or(AgentId(u32::MAX), |agent| agent.id)
        })
    }

    fn file_named(
        workspace: &Entity<Workspace>,
        source: ReviewSource,
        name: &str,
        cx: &VisualTestContext,
    ) -> usize {
        workspace.read_with(cx, |workspace, _| {
            workspace
                .data
                .task_diff(TaskId(0), source)
                .and_then(|diff| diff.files.iter().position(|file| file.path.ends_with(name)))
                .unwrap_or(usize::MAX)
        })
    }

    /// `level name` of each row of the tree, folders with a slash.
    fn outline(review: &Entity<ReviewView>, cx: &VisualTestContext) -> Vec<String> {
        review.read_with(cx, |review, _| {
            review
                .tree_rows()
                .iter()
                .map(|entry| {
                    let slash = matches!(entry.kind, EntryKind::Folder { .. });

                    format!(
                        "{} {}{}",
                        entry.level,
                        entry.name,
                        if slash { "/" } else { "" }
                    )
                })
                .collect()
        })
    }

    fn focus_tree(review: &Entity<ReviewView>, cx: &mut VisualTestContext) {
        let handle = review.read_with(cx, |review, _| review.tree_focus().clone());

        cx.update(|window, cx| window.focus(&handle, cx));
        redraw(cx);
    }

    fn put_cursor(review: &Entity<ReviewView>, row: usize, cx: &mut VisualTestContext) {
        review.update(cx, |review, cx| review.put_cursor(row, cx));
        redraw(cx);
    }

    fn cursor_row(review: &Entity<ReviewView>, cx: &VisualTestContext) -> Option<usize> {
        review.read_with(cx, |review, _| review.tree_cursor_row())
    }

    #[gpui::test]
    fn home_and_end_move_the_tree_cursor_to_the_first_and_last_row(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        focus_tree(&review, cx);
        put_cursor(&review, 2, cx);
        let rows = review.read_with(cx, |review, _| review.tree_rows().len());

        cx.simulate_keystrokes("end");
        let last = cursor_row(&review, cx);
        cx.simulate_keystrokes("home");
        let first = cursor_row(&review, cx);

        assert_eq!(last, Some(rows - 1));
        assert_eq!(first, Some(0));
    }

    fn row_named(review: &Entity<ReviewView>, name: &str, cx: &VisualTestContext) -> usize {
        review.read_with(cx, |review, _| {
            review
                .tree_rows()
                .iter()
                .position(|entry| entry.name == name)
                .unwrap_or(usize::MAX)
        })
    }

    /// The 1-based place of a row among the rows with the same parent, and their number.
    fn set_of(entries: &[Entry], index: usize) -> (Option<usize>, Option<usize>) {
        let parent = entries[index].parent;
        let siblings =
            |range: &[Entry]| range.iter().filter(|entry| entry.parent == parent).count();

        (Some(siblings(&entries[..=index])), Some(siblings(entries)))
    }

    fn node_of(
        row: Option<TreeRow>,
        cx: &mut VisualTestContext,
    ) -> (Option<Role>, gpui::accesskit::Node) {
        use gpui::{Element as _, RenderOnce as _};

        let Some(row) = row else {
            return (None, gpui::accesskit::Node::new(Role::Unknown));
        };

        cx.update(|window, cx| {
            let element = row.render(window, cx).into_element();
            let mut node = gpui::accesskit::Node::new(Role::Unknown);

            element.write_a11y_info(&mut node);

            (element.a11y_role(), node)
        })
    }

    #[gpui::test]
    fn the_file_list_is_a_folder_tree_without_a_grouping_control(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);

        let rows = outline(&review, cx);

        assert_eq!(rows[0], "0 benches/");
        assert_eq!(rows[1], "1 grid.rs");
        assert_eq!(rows[2], "0 crates/");
        assert!(rows.contains(&"2 src/".to_owned()), "{rows:?}");
        assert!(rows.contains(&"1 swarm-ui/src/".to_owned()), "{rows:?}");
        assert_eq!(rows.last().map(String::as_str), Some("0 Cargo.lock"));
        assert!(rows.iter().all(|row| !row.contains("Other changes")));
        let progress = cx.debug_bounds("review-progress");
        let tree = cx.debug_bounds("review-tree");

        let gap = progress
            .zip(tree)
            .map(|(progress, tree)| tree.top() - progress.bottom());
        assert!(
            gap.is_some_and(|gap| gap < px(16.)),
            "something sits between the progress bar and the tree: {gap:?}"
        );
    }

    #[gpui::test]
    fn tree_rows_have_roles_levels_and_expanded_and_selected_states(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        put_cursor(&review, 2, cx);

        let rows = review.update(cx, |review, cx| {
            let colors = cx.theme().colors().clone();
            let cursor = review.tree_cursor_row();
            let task = review.task().unwrap_or(TaskId(0));

            review
                .tree_rows()
                .to_vec()
                .iter()
                .enumerate()
                .map(|(index, entry)| {
                    let row = review.nav_row(
                        index,
                        entry,
                        (cursor == Some(index), false),
                        task,
                        &colors,
                        cx,
                    );

                    (entry.clone(), row)
                })
                .collect::<Vec<_>>()
        });

        assert!(rows.len() > 8);
        let entries: Vec<Entry> = rows.iter().map(|(entry, _)| entry.clone()).collect();

        for (index, (entry, row)) in rows.into_iter().enumerate() {
            let (role, node) = node_of(row, cx);

            assert_eq!(role, Some(Role::TreeItem), "row {index}");
            assert_eq!(node.level(), Some(entry.level + 1), "row {index}");
            assert_eq!(
                (node.position_in_set(), node.size_of_set()),
                set_of(&entries, index),
                "row {index}"
            );
            assert_eq!(node.is_selected(), Some(index == 2), "row {index}");
            match entry.kind {
                EntryKind::Folder { open } => {
                    assert_eq!(node.is_expanded(), Some(open), "row {index}");
                    assert_eq!(node.label(), Some(&*entry.name), "row {index}");
                }
                EntryKind::File { .. } => {
                    assert_eq!(node.is_expanded(), None, "row {index}");
                    let label = node.label().unwrap_or_default();
                    assert!(label.contains("addition"), "{label}");
                }
            }
        }
    }

    #[gpui::test]
    fn the_up_and_down_arrows_move_the_cursor_and_stop_at_the_ends(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        focus_tree(&review, cx);
        let last = review.read_with(cx, |review, _| review.tree_rows().len() - 1);
        put_cursor(&review, 0, cx);

        cx.simulate_keystrokes("down");
        let down = cursor_row(&review, cx);
        cx.simulate_keystrokes("up");
        let up = cursor_row(&review, cx);
        cx.simulate_keystrokes("up");
        let top = cursor_row(&review, cx);
        put_cursor(&review, last, cx);
        cx.simulate_keystrokes("down");
        let bottom = cursor_row(&review, cx);

        assert_eq!(
            (down, up, top, bottom),
            (Some(1), Some(0), Some(0), Some(last))
        );
        let selected = review.read_with(cx, |review, _| review.selected_file());
        assert_eq!(
            selected,
            Some(file_named(&workspace, ReviewSource::Live, "lib.rs", cx))
        );
    }

    #[gpui::test]
    fn the_left_and_right_arrows_close_open_and_step_through_folders(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        focus_tree(&review, cx);
        let rows = outline(&review, cx);
        put_cursor(&review, 0, cx);

        cx.simulate_keystrokes("left");
        let closed = outline(&review, cx);
        cx.simulate_keystrokes("right");
        let reopened = outline(&review, cx);
        cx.simulate_keystrokes("right");
        let first_child = cursor_row(&review, cx);
        cx.simulate_keystrokes("right");
        let on_a_file = cursor_row(&review, cx);
        cx.simulate_keystrokes("left");
        let parent = cursor_row(&review, cx);

        assert_eq!(rows[..2], ["0 benches/", "1 grid.rs"]);
        assert_eq!(closed[..2], ["0 benches/", "0 crates/"]);
        assert_eq!(reopened, rows);
        assert_eq!(
            (first_child, on_a_file, parent),
            (Some(1), Some(1), Some(0))
        );
    }

    #[gpui::test]
    fn enter_and_space_open_a_file_in_the_diff_and_toggle_a_folder(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        focus_tree(&review, cx);
        let glyphs = file_named(&workspace, ReviewSource::Live, "glyphs.rs", cx);
        let grid = file_named(&workspace, ReviewSource::Live, "benches/grid.rs", cx);

        put_cursor(&review, row_named(&review, "glyphs.rs", cx), cx);
        let before = review.read_with(cx, |review, _| review.selected_file());
        cx.simulate_keystrokes("enter");
        let by_enter = review.read_with(cx, |review, _| review.selected_file());

        put_cursor(&review, row_named(&review, "grid.rs", cx), cx);
        cx.simulate_keystrokes("space");
        let by_space = review.read_with(cx, |review, _| review.selected_file());

        put_cursor(&review, 0, cx);
        cx.simulate_keystrokes("enter");
        let folded = outline(&review, cx).len();
        cx.simulate_keystrokes("space");
        let unfolded = outline(&review, cx).len();

        assert_ne!(before, Some(glyphs));
        assert_eq!(by_enter, Some(glyphs));
        assert_eq!(by_space, Some(grid));
        assert!(folded < unfolded);
    }

    #[gpui::test]
    fn moving_the_cursor_does_not_open_a_file_and_clicking_does(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        focus_tree(&review, cx);
        let before = review.read_with(cx, |review, _| review.selected_file());

        cx.simulate_keystrokes("down down down");
        let after_arrows = review.read_with(cx, |review, _| review.selected_file());
        let glyphs = file_named(&workspace, ReviewSource::Live, "glyphs.rs", cx);
        click(
            Box::leak(format!("review-nav-file-{glyphs}").into_boxed_str()),
            cx,
        );
        let after_click = review.read_with(cx, |review, _| review.selected_file());

        assert_eq!(before, after_arrows);
        assert_eq!(after_click, Some(glyphs));
    }

    #[gpui::test]
    fn j_and_k_still_work_while_the_tree_has_focus(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        focus_tree(&review, cx);
        let first = review.read_with(cx, |review, _| review.selected_file());

        cx.simulate_keystrokes("j");
        let second = review.read_with(cx, |review, _| review.selected_file());
        cx.simulate_keystrokes("v");
        let viewed = review.read_with(cx, |review, _| review.viewed_count());
        cx.simulate_keystrokes("k");
        let back = review.read_with(cx, |review, _| review.selected_file());

        assert_ne!(first, second);
        assert_eq!(first, back);
        assert_eq!(viewed, 1);
    }

    #[gpui::test]
    fn the_tree_is_one_stop_for_tab(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        focus_tree(&review, cx);
        let handle = review.read_with(cx, |review, _| review.tree_focus().clone());
        let inside = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| handle.contains_focused(window, cx))
        };

        let start = inside(cx);
        cx.simulate_keystrokes("tab");
        let after_tab = inside(cx);
        cx.simulate_keystrokes("shift-tab");
        let after_back = (inside(cx), cx.update(|window, _| handle.is_focused(window)));

        assert!(start);
        assert!(!after_tab, "Tab stayed inside the tree");
        assert_eq!(after_back, (true, true));
    }

    #[gpui::test]
    fn closed_folders_stay_closed_across_a_diff_refresh(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        let open = outline(&review, cx);

        click("review-nav-folder-0", cx);
        let closed = outline(&review, cx);
        change_first_file(&workspace, cx);
        let refreshed = outline(&review, cx);

        assert_eq!(closed[0], "0 benches/");
        assert_eq!(closed.len(), open.len() - 1);
        assert_eq!(refreshed, closed, "a refresh opened the folder again");
    }

    #[gpui::test]
    fn the_same_path_in_two_worktrees_shows_its_agent_on_each_row(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        workspace.update(cx, |workspace, _| {
            let key = (swarm_protocol::TaskId(0), ReviewSource::Live);
            let Some(diff) = workspace.data.diffs.get_mut(&key) else {
                return;
            };
            let mut changed = (**diff).clone();
            let pty_io = changed
                .files
                .iter()
                .find(|file| file.path.ends_with("pty.rs"))
                .map(|file| (file.worktree.clone(), file.agent));
            let mut copy = changed.files[0].clone();

            if let Some((worktree, agent)) = pty_io {
                copy.worktree = worktree;
                copy.agent = agent;
                copy.digest += 1;
            }
            changed.files.push(copy);
            changed.fingerprint += 1;
            *diff = Rc::new(changed);
        });
        let review = open_review(&workspace, cx);

        let (rows, labels) = review.update(cx, |review, cx| {
            let colors = cx.theme().colors().clone();
            let task = review.task().unwrap_or(TaskId(0));
            let rows = review.tree_rows().to_vec();
            let labels: Vec<_> = rows
                .iter()
                .enumerate()
                .filter(|(_, entry)| entry.agent.is_some())
                .filter_map(|(index, entry)| {
                    review.nav_row(index, entry, (false, false), task, &colors, cx)
                })
                .collect();

            (rows, labels.len())
        });
        let repeated: Vec<_> = rows
            .iter()
            .filter(|entry| entry.name == "lib.rs")
            .map(|entry| entry.agent.as_ref().map(ToString::to_string))
            .collect();

        assert_eq!(repeated.len(), 2);
        assert!(repeated.iter().all(Option::is_some));
        assert_ne!(repeated[0], repeated[1]);
        assert_eq!(labels, 2);
        assert!(
            rows.iter()
                .filter(|entry| entry.name != "lib.rs")
                .all(|entry| entry.agent.is_none())
        );
    }

    #[gpui::test]
    fn split_pairs_rows_and_unified_lists_each_line(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);

        let unified = review.read_with(cx, |review, _| review.rows().to_vec());
        review.update(cx, |review, cx| review.set_style(DiffStyle::Split, cx));
        let split = review.read_with(cx, |review, _| review.rows().to_vec());

        assert!(unified.iter().any(|row| matches!(row, Row::Line { .. })));
        assert!(!unified.iter().any(|row| matches!(row, Row::Pair { .. })));
        assert!(split.iter().any(|row| matches!(row, Row::Pair { .. })));
        assert!(split.len() < unified.len());
        redraw(cx);
    }

    #[gpui::test]
    fn binary_and_truncated_files_show_their_notes(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        workspace.update(cx, |workspace, _| {
            let key = (swarm_protocol::TaskId(0), ReviewSource::Live);
            let mut diff = sample_diff(
                swarm_protocol::TaskId(0),
                ReviewSource::Live,
                [swarm_protocol::AgentId(1); 3],
            );
            diff.files[0].binary = true;
            diff.files[0].hunks.clear();
            diff.files[1].truncated = true;
            diff.files[1].additions += 1_000;
            workspace.data.diffs.insert(key, Rc::new(diff));
        });
        let review = open_review(&workspace, cx);

        let rows = review.read_with(cx, |review, _| review.rows().to_vec());

        assert!(rows.iter().any(|row| matches!(
            row,
            Row::Note {
                note: Note::Binary,
                ..
            }
        )));
        assert!(rows.iter().any(|row| matches!(
            row,
            Row::Note {
                note: Note::Truncated(1_000),
                ..
            }
        )));
    }

    #[gpui::test]
    fn the_source_defaults_to_live_while_workers_run_and_merged_after(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);

        let running = workspace.read_with(cx, |workspace, _| workspace.review_source(TaskId(0)));
        workspace.update(cx, |workspace, _| {
            for agent in &mut workspace.data.agents {
                agent.status = AgentStatus::Done;
            }
        });
        let done = workspace.read_with(cx, |workspace, _| workspace.review_source(TaskId(0)));
        open_review(&workspace, cx);
        workspace.update(cx, |workspace, cx| {
            workspace.set_review_source(ReviewSource::Live, cx);
        });
        let chosen = workspace.read_with(cx, |workspace, _| workspace.review_source(TaskId(0)));

        assert_eq!(running, ReviewSource::Live);
        assert_eq!(done, ReviewSource::Merged);
        assert_eq!(chosen, ReviewSource::Live);
    }

    #[gpui::test]
    fn the_first_open_decides_the_source_and_it_sticks(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        open_review(&workspace, cx);
        workspace.update(cx, |workspace, _| {
            for agent in &mut workspace.data.agents {
                agent.status = AgentStatus::Done;
            }
        });
        workspace.update(cx, |_, cx| cx.notify());
        redraw(cx);

        let source = workspace.read_with(cx, |workspace, _| workspace.review_source(TaskId(0)));

        assert_eq!(source, ReviewSource::Live);
    }

    fn change_first_file(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) {
        workspace.update(cx, |workspace, cx| {
            let key = (swarm_protocol::TaskId(0), ReviewSource::Live);
            if let Some(diff) = workspace.data.diffs.get_mut(&key) {
                let mut changed = (**diff).clone();
                changed.fingerprint += 1;
                changed.files[0].digest += 1;
                changed.files[0].hunks = vec![DiffHunk {
                    old_start: 1,
                    old_lines: 1,
                    new_start: 1,
                    new_lines: 1,
                    section: String::new(),
                    lines: vec![DiffLine {
                        kind: DiffLineKind::Added,
                        text: "different".into(),
                    }],
                }];
                *diff = Rc::new(changed);
            }
            cx.notify();
        });
        redraw(cx);
    }

    #[gpui::test]
    fn viewing_collapses_the_card_and_a_changed_file_is_no_longer_viewed(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);

        let before = review.read_with(cx, |review, _| review.rows().len());
        review.update(cx, |review, cx| review.toggle_viewed(0, cx));
        let (viewed, collapsed, after) = review.read_with(cx, |review, _| {
            (
                review.is_file_viewed(0),
                review.is_collapsed(0),
                review.rows().len(),
            )
        });
        change_first_file(&workspace, cx);
        let (still, open) = review.read_with(cx, |review, _| {
            (review.is_file_viewed(0), review.is_collapsed(0))
        });

        assert!(viewed && collapsed && after < before);
        assert!(!still && !open);
    }

    #[gpui::test]
    fn the_chevron_toggles_a_card_without_marking_it_viewed(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);

        review.update(cx, |review, cx| review.toggle_collapsed(0, cx));
        let closed = review.read_with(cx, |review, _| {
            (review.is_collapsed(0), review.is_file_viewed(0))
        });
        review.update(cx, |review, cx| review.toggle_collapsed(0, cx));
        let open = review.read_with(cx, |review, _| review.is_collapsed(0));

        assert_eq!(closed, (true, false));
        assert!(!open);
    }

    #[gpui::test]
    fn j_k_and_v_move_and_mark_files(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        let first = review.read_with(cx, |review, _| review.selected_file());

        cx.simulate_keystrokes("j");
        let second = review.read_with(cx, |review, _| review.selected_file());
        cx.simulate_keystrokes("k");
        let back = review.read_with(cx, |review, _| review.selected_file());
        cx.simulate_keystrokes("v");
        let viewed = review.read_with(cx, |review, _| review.viewed_count());

        assert_ne!(first, second);
        assert_eq!(first, back);
        assert_eq!(viewed, 1);
    }

    #[gpui::test]
    fn down_after_j_stays_on_the_new_file(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);

        cx.simulate_keystrokes("down");
        cx.simulate_keystrokes("j");
        cx.simulate_keystrokes("down");

        let (selected, cursor) = review.read_with(cx, |review, _| {
            (
                review.selected_file(),
                review.cursor_pos().map(|pos| pos.file as usize),
            )
        });

        assert!(selected.is_some());
        assert_eq!(cursor, selected);
    }

    fn node_of_element(element: impl IntoElement) -> gpui::accesskit::Node {
        use gpui::Element as _;

        let element = element.into_element();
        let mut node = gpui::accesskit::Node::new(element.a11y_role().unwrap_or(Role::Unknown));

        element.write_a11y_info(&mut node);

        node
    }

    #[gpui::test]
    fn the_review_controls_carry_their_names(cx: &mut TestAppContext) {
        use gpui::RenderOnce as _;

        let (workspace, cx) = setup(cx);
        open_review(&workspace, cx);
        let colors = cx.update(|_, cx| cx.theme().colors().clone());

        let progress = node_of_element(progress_bar(1, 4, &colors));
        let approve = cx.update(|window, cx| {
            let button = next_step_button(false, true, PrOffer::None, workspace.downgrade());

            node_of_element(button.render(window, cx))
        });

        assert_eq!(progress.label(), Some("1 of 4 files viewed"));
        assert_eq!(approve.label(), Some("Approve"));
        assert_eq!(approve.role(), Role::Button);
    }

    #[gpui::test]
    fn the_progress_bar_has_a_value_between_a_minimum_and_a_maximum(cx: &mut TestAppContext) {
        let (_workspace, cx) = setup(cx);
        let colors = cx.update(|_, cx| cx.theme().colors().clone());

        let node = node_of_element(progress_bar(3, 8, &colors));

        assert_eq!(node.role(), Role::ProgressIndicator);
        assert_eq!(node.numeric_value(), Some(3.));
        assert_eq!(node.min_numeric_value(), Some(0.));
        assert_eq!(node.max_numeric_value(), Some(8.));
    }

    #[test]
    fn request_changes_reads_the_count_as_comments() {
        assert_eq!(
            request_changes_labels(2),
            (
                "Request changes \u{b7} 2".to_owned(),
                "Request changes, 2 comments".to_owned()
            )
        );
        assert_eq!(request_changes_labels(1).1, "Request changes, 1 comment");
        assert_eq!(request_changes_labels(0).1, "Request changes");
    }

    fn file_diff(change: FileChange) -> FileDiff {
        FileDiff {
            worktree: PathBuf::from("/w"),
            path: PathBuf::from("src/a.rs"),
            agent: None,
            change,
            mode_change: None,
            additions: 3,
            deletions: 1,
            binary: false,
            hunks: Vec::new(),
            truncated: false,
            digest: 0,
            fold: None,
        }
    }

    #[test]
    fn a_file_header_names_the_change_the_agent_and_the_comments() {
        let added = header_label(
            "src/a.rs",
            &file_diff(FileChange::Added),
            Some("pty-io"),
            2,
            None,
        );
        let deleted = header_label("src/a.rs", &file_diff(FileChange::Deleted), None, 0, None);
        let plain = header_label("src/a.rs", &file_diff(FileChange::Modified), None, 0, None);

        assert_eq!(
            added,
            "src/a.rs, Added, 3 additions, 1 deletion, by pty-io, 2 comments"
        );
        assert_eq!(deleted, "src/a.rs, Deleted, 3 additions, 1 deletion");
        assert_eq!(plain, "src/a.rs, 3 additions, 1 deletion");
    }

    #[test]
    fn the_two_gutter_buttons_of_a_line_say_what_they_do() {
        assert_eq!(select_label(DiffSide::Old, 12), "Select old line 12");
        assert_eq!(comment_label(DiffSide::Old, 12), "Comment on old line 12");
        assert_ne!(
            select_label(DiffSide::New, 12),
            comment_label(DiffSide::New, 12)
        );
        assert_ne!(
            select_label(DiffSide::Old, 12),
            select_label(DiffSide::New, 12)
        );
    }

    #[gpui::test]
    fn the_cursor_ring_shows_only_while_the_diff_has_focus(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);

        cx.simulate_keystrokes("down");
        let in_diff = cx.update(|window, cx| review.read(cx).shown_cursor(window, cx));
        focus_tree(&review, cx);
        let in_tree = cx.update(|window, cx| review.read(cx).shown_cursor(window, cx));

        assert!(in_diff.is_some());
        assert!(in_tree.is_none());
    }

    #[gpui::test]
    fn the_diff_holds_focus_when_review_opens(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        let body = review.read_with(cx, |review, _| review.body_focus().clone());

        assert!(focused(&body, cx));
        assert!(cx.debug_bounds("review-progress").is_some());
    }

    #[gpui::test]
    fn an_empty_review_still_draws_the_diff_focus_target(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);

        review.update(cx, ReviewView::clear);
        redraw(cx);

        assert!(
            cx.debug_bounds("review-empty").is_some() || cx.debug_bounds("review-body").is_some()
        );
    }

    #[gpui::test]
    fn the_empty_body_leaves_the_speaking_to_its_status(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);

        let body = review.read_with(cx, |review, cx| {
            let colors = cx.theme().colors().clone();

            spoken(review.empty_body("No changes", &colors))
        });

        assert_eq!(body.role, Some(Role::Group));
        assert_eq!(body.label, None);
    }

    #[gpui::test]
    fn alt_arrows_switch_the_side_of_the_split_cursor(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        review.update(cx, |review, cx| review.set_style(DiffStyle::Split, cx));
        redraw(cx);

        cx.simulate_keystrokes("down");
        cx.simulate_keystrokes("alt-right");
        let right = review.read_with(cx, |review, _| review.cursor_pos().map(|pos| pos.side));
        cx.simulate_keystrokes("alt-left");
        let left = review.read_with(cx, |review, _| review.cursor_pos().map(|pos| pos.side));

        assert_eq!(right, Some(DiffSide::New));
        assert_eq!(left, Some(DiffSide::Old));
    }

    #[gpui::test]
    fn resolving_a_thread_moves_focus_to_its_folded_card(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = thread_three(&workspace, cx);
        let card = review.update(cx, |review, cx| review.folded_focus(CommentId(3), cx));

        click("comment-resolve-3", cx);
        redraw(cx);

        assert!(focused(&card, cx));
    }

    #[gpui::test]
    fn folding_a_thread_moves_focus_to_its_folded_card(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = thread_three(&workspace, cx);
        let card = review.update(cx, |review, cx| review.folded_focus(CommentId(3), cx));
        click("comment-resolve-3", cx);
        click("comment-folded-3", cx);

        click("comment-fold-3", cx);
        redraw(cx);

        assert!(focused(&card, cx));
    }

    #[gpui::test]
    fn deleting_a_comment_does_not_drop_focus_to_the_window(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = thread_three(&workspace, cx);
        change_comment(
            &workspace,
            CommentId(3),
            |comment| {
                comment.state = swarm_protocol::CommentState::Pending;
                comment.sent_at = None;
                comment.delivered_at = None;
            },
            cx,
        );

        click("comment-delete-3", cx);
        redraw(cx);

        let landed = cx.update(|window, cx| {
            let body = review.read(cx).body_focus().clone();

            window.focused(cx).is_some() && body.contains_focused(window, cx)
        });
        assert!(landed);
    }

    #[gpui::test]
    fn removing_the_filter_chip_moves_focus_to_the_file_tree(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let pty_io = agent_named(&workspace, "pty-io", cx);
        workspace.update(cx, |workspace, cx| {
            workspace.view_file_diff(pty_io, PathBuf::from("crates/swarm-term/src/pty.rs"), cx);
        });
        redraw(cx);
        let review = workspace.read_with(cx, |workspace, _| workspace.review.clone());
        let tree = review.read_with(cx, |review, _| review.tree_focus().clone());

        click("review-filter", cx);

        assert!(focused(&tree, cx));
    }

    #[gpui::test]
    fn view_diff_filters_to_one_agent_and_jumps_to_the_file(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let pty_io = agent_named(&workspace, "pty-io", cx);

        workspace.update(cx, |workspace, cx| {
            workspace.view_file_diff(pty_io, PathBuf::from("crates/swarm-term/src/pty.rs"), cx);
        });
        redraw(cx);

        let review = workspace.read_with(cx, |workspace, _| workspace.review.clone());
        let (shown, selected, rows) = review.read_with(cx, |review, _| {
            let selected = review.selected_file().and_then(|file| {
                review
                    .diff()
                    .and_then(|diff| diff.files.get(file))
                    .map(|file| file.path.clone())
            });

            (
                review.shown_files().len(),
                selected,
                review.tree_rows().len(),
            )
        });

        assert_eq!(shown, 3);
        assert_eq!(
            selected,
            Some(PathBuf::from("crates/swarm-term/src/pty.rs"))
        );
        assert_eq!(rows, 5, "Cargo.lock and one folder with two files");
        assert!(cx.debug_bounds("review-filter").is_some());

        click("review-filter", cx);
        let shown = review.read_with(cx, |review, _| review.shown_files().len());
        assert_eq!(shown, 11);
    }

    #[gpui::test]
    fn opening_review_through_the_view_switch_clears_the_filter(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let pty_io = agent_named(&workspace, "pty-io", cx);
        workspace.update(cx, |workspace, cx| workspace.view_agent_diff(pty_io, cx));
        workspace.update(cx, |workspace, cx| workspace.set_view(View::Review, cx));

        let filter = workspace.read_with(cx, |workspace, _| workspace.review_agent);

        assert_eq!(filter, None);
    }

    fn approve_state(workspace: &Entity<Workspace>, cx: &VisualTestContext) -> Option<u64> {
        workspace.read_with(cx, |workspace, _| {
            workspace
                .data
                .task(TaskId(0))
                .and_then(|task| task.approved)
        })
    }

    #[gpui::test]
    fn approve_is_disabled_in_live_and_works_in_merged(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        workspace.update(cx, |workspace, _| workspace.data.comments.clear());
        open_review(&workspace, cx);

        click("review-approve", cx);
        let in_live = approve_state(&workspace, cx);

        workspace.update(cx, |workspace, cx| {
            workspace.set_review_source(ReviewSource::Merged, cx);
        });
        redraw(cx);
        click("review-approve", cx);
        let in_merged = approve_state(&workspace, cx);
        let next = cx.debug_bounds("review-create-pr").is_some();

        assert_eq!(in_live, None);
        assert_eq!(in_merged, Some(0x22));
        assert!(next, "an approved task offers Create PR");
    }

    #[gpui::test]
    fn an_approval_of_an_older_diff_does_not_count(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        workspace.update(cx, |workspace, _| workspace.data.comments.clear());
        workspace.update(cx, |workspace, cx| {
            if let Some(task) = workspace.data.tasks.first_mut() {
                task.approved = Some(1);
            }
            workspace.set_review_source(ReviewSource::Merged, cx);
        });
        open_review(&workspace, cx);

        click("review-approve", cx);

        assert_eq!(approve_state(&workspace, cx), Some(0x22));
    }

    #[gpui::test]
    fn the_changes_panel_lists_the_live_diff_as_a_tree(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        redraw(cx);

        let list = workspace.read_with(cx, |workspace, _| workspace.changes_list.clone());
        let (rows, files) =
            list.read_with(cx, |list, _| (list.tree_rows().to_vec(), list.file_count()));
        let stat = workspace.read_with(cx, |workspace, _| workspace.data.live_stat(TaskId(0)));

        assert_eq!(files, 11);
        assert!(
            rows.iter()
                .any(|row| row.name == "swarm-ui/src" && row.level == 1)
        );
        assert!(rows.iter().any(|row| row.name == "src" && row.level == 2));
        assert_eq!(rows[0].level, 0);
        assert_eq!((stat.additions, stat.deletions), (2_623, 394));
    }

    fn changes_outline(
        list: &Entity<crate::panels::ChangesList>,
        cx: &VisualTestContext,
    ) -> Vec<String> {
        list.read_with(cx, |list, _| {
            list.tree_rows()
                .iter()
                .map(|entry| format!("{} {}", entry.level, entry.name))
                .collect()
        })
    }

    #[gpui::test]
    fn the_changes_panel_rows_are_tree_items_with_levels_and_expanded_states(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = setup(cx);
        redraw(cx);
        let list = workspace.read_with(cx, |workspace, _| workspace.changes_list.clone());
        list.update(cx, |list, cx| list.put_cursor_for_test(1, cx));

        let rows = list.update(cx, |list, cx| {
            (0..list.tree_rows().len())
                .map(|index| {
                    (
                        list.tree_rows()[index].clone(),
                        list.tree_row(index, false, cx),
                    )
                })
                .collect::<Vec<_>>()
        });

        assert!(rows.len() > 8);
        let entries: Vec<Entry> = rows.iter().map(|(entry, _)| entry.clone()).collect();
        for (index, (entry, row)) in rows.into_iter().enumerate() {
            let (role, node) = node_of(row, cx);

            assert_eq!(role, Some(Role::TreeItem));
            assert_eq!(node.level(), Some(entry.level + 1));
            assert_eq!(
                (node.position_in_set(), node.size_of_set()),
                set_of(&entries, index),
                "row {index}"
            );
            assert_eq!(node.is_selected(), Some(index == 1));
            assert_eq!(
                node.is_expanded(),
                match entry.kind {
                    EntryKind::Folder { open } => Some(open),
                    EntryKind::File { .. } => None,
                }
            );
        }
    }

    #[gpui::test]
    fn the_changes_tree_stands_on_its_first_row_when_it_gets_focus_without_a_cursor(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = setup(cx);
        redraw(cx);
        let list = workspace.read_with(cx, |workspace, _| workspace.changes_list.clone());
        let handle = list.read_with(cx, |list, _| list.tree_focus().clone());
        let first_row = |cx: &mut VisualTestContext| {
            let focused = cx.update(|window, _| handle.is_focused(window));
            let row = list.update(cx, |list, cx| list.tree_row(0, focused, cx));

            node_of(row, cx).1.is_selected()
        };
        let unfocused = first_row(cx);

        cx.update(|window, cx| window.focus(&handle, cx));
        redraw(cx);
        let focused = first_row(cx);
        let at = list.read_with(cx, |list, _| list.cursor_at());
        cx.simulate_keystrokes("down");
        let after_down = list.read_with(cx, |list, _| list.cursor_at());

        assert_eq!(
            unfocused,
            Some(false),
            "a tree nobody touched shows a selection"
        );
        assert_eq!(focused, Some(true));
        assert_eq!(at, Some(0));
        assert_eq!(after_down, Some(1), "the first arrow skipped the first row");
    }

    #[gpui::test]
    fn a_click_on_a_file_of_the_changes_panel_opens_review_at_it(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        redraw(cx);
        let theme = file_named(&workspace, ReviewSource::Live, "theme.rs", cx);

        click(
            Box::leak(format!("change-file-{theme}").into_boxed_str()),
            cx,
        );

        let view = workspace.read_with(cx, |workspace, _| workspace.view);
        let review = workspace.read_with(cx, |workspace, _| workspace.review.clone());
        let selected = review.read_with(cx, |review, _| review.selected_file());
        assert_eq!(view, View::Review);
        assert_eq!(selected, Some(theme));
    }

    #[gpui::test]
    fn the_changes_panel_tree_takes_arrow_keys_and_enter_opens_review(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        redraw(cx);
        let list = workspace.read_with(cx, |workspace, _| workspace.changes_list.clone());
        let handle = list.read_with(cx, |list, _| list.tree_focus().clone());
        cx.update(|window, cx| window.focus(&handle, cx));
        redraw(cx);
        let open = changes_outline(&list, cx);

        let first = list.read_with(cx, |list, _| list.cursor_at());
        cx.simulate_keystrokes("left");
        let closed = changes_outline(&list, cx);
        cx.simulate_keystrokes("right");
        let reopened = changes_outline(&list, cx);
        cx.simulate_keystrokes("down");
        cx.simulate_keystrokes("enter");

        let view = workspace.read_with(cx, |workspace, _| workspace.view);
        let review = workspace.read_with(cx, |workspace, _| workspace.review.clone());
        let selected = review
            .read_with(cx, |review, _| review.selected_file())
            .and_then(|file| {
                workspace.read_with(cx, |workspace, _| {
                    workspace
                        .data
                        .task_diff(TaskId(0), ReviewSource::Live)
                        .and_then(|diff| diff.files.get(file).map(|file| file.path.clone()))
                })
            });
        assert_eq!(first, Some(0));
        assert!(closed.len() < open.len());
        assert_eq!(reopened, open);
        assert_eq!(view, View::Review);
        assert_eq!(selected, Some(PathBuf::from("benches/grid.rs")));
    }

    #[gpui::test]
    fn the_changes_panel_keeps_its_closed_folders_across_a_diff_refresh(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        redraw(cx);
        let list = workspace.read_with(cx, |workspace, _| workspace.changes_list.clone());

        click("change-folder-0", cx);
        let closed = changes_outline(&list, cx);
        change_first_file(&workspace, cx);
        let refreshed = changes_outline(&list, cx);

        assert_eq!(closed[0], "0 benches");
        assert_eq!(closed[1], "0 crates");
        assert_eq!(refreshed, closed);
    }

    fn selector(text: String) -> &'static str {
        Box::leak(text.into_boxed_str())
    }

    /// The row has a 16px image icon, in the middle of the row.
    fn assert_icon_on(row: &str, cx: &mut VisualTestContext) {
        let bounds = cx.debug_bounds(selector(row.to_owned()));
        let icon = cx.debug_bounds(selector(format!("{row}-file-icon")));

        assert!(bounds.is_some(), "{row} is not on screen");
        assert_eq!(
            icon.map(|icon| icon.size),
            Some(gpui::size(px(16.), px(16.))),
            "{row} has no image icon"
        );
        assert_eq!(
            icon.map(|icon| icon.center().y),
            bounds.map(|row| row.center().y)
        );
    }

    #[gpui::test]
    fn the_review_tree_shows_a_file_icon_on_every_row(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let _review = open_review(&workspace, cx);
        let glyphs = file_named(&workspace, ReviewSource::Live, "glyphs.rs", cx);

        assert_icon_on("review-nav-folder-0", cx);
        assert_icon_on(&format!("review-nav-file-{glyphs}"), cx);
    }

    #[gpui::test]
    fn the_changes_panel_shows_a_file_icon_on_every_row(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        redraw(cx);
        let theme = file_named(&workspace, ReviewSource::Live, "theme.rs", cx);

        assert_icon_on("change-folder-0", cx);
        assert_icon_on(&format!("change-file-{theme}"), cx);
    }

    #[gpui::test]
    fn the_files_panel_shows_a_file_icon_on_every_row(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        workspace.update(cx, |workspace, cx| {
            workspace.set_view(View::Terminals, cx);
            workspace.right_panel = Some(crate::workspace::RightPanel::Files);
        });
        redraw(cx);

        let rows = workspace.read_with(cx, |workspace, _| workspace.data.file_tree.len());
        let (folder, file) = workspace.read_with(cx, |workspace, _| {
            let tree = &workspace.data.file_tree;

            (
                tree.iter().position(|entry| entry.is_dir),
                tree.iter().position(|entry| !entry.is_dir),
            )
        });

        assert!(rows > 0);
        for row in [folder, file] {
            let row = row.expect("the sample tree has folders and files");

            assert_icon_on(&format!("files-row-{row}"), cx);
        }
    }

    /// Opens Review on Merged, where the folded lock file is file 0.
    fn open_merged(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Entity<ReviewView> {
        use_source(workspace, ReviewSource::Merged, cx);

        let review = open_review(workspace, cx);

        assert_eq!(
            file_named(workspace, ReviewSource::Merged, "Cargo.lock", cx),
            0
        );

        review
    }

    /// The rows of one file card.
    fn card_rows(review: &Entity<ReviewView>, file: usize, cx: &VisualTestContext) -> Vec<Row> {
        review.read_with(cx, |review, _| {
            review
                .rows()
                .iter()
                .copied()
                .filter(|row| row.file() == Some(file))
                .collect()
        })
    }

    #[gpui::test]
    fn a_folded_file_is_one_header_row_with_its_tag_and_a_show_diff_button(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = setup(cx);
        let review = open_merged(&workspace, cx);
        let large = file_named(&workspace, ReviewSource::Merged, "glyphs.rs", cx);

        for file in [0, large] {
            assert_eq!(
                card_rows(&review, file, cx),
                [Row::Header {
                    file: u32::try_from(file).unwrap_or(0)
                }],
                "file {file} is more than a header"
            );
        }
        redraw(cx);

        assert!(cx.debug_bounds("review-fold-0").is_some(), "the tag");
        assert!(
            cx.debug_bounds("review-show-diff-0").is_some(),
            "the button"
        );
        assert!(cx.debug_bounds("review-toggle-0").is_none());
        let normal = file_named(&workspace, ReviewSource::Merged, "benches/grid.rs", cx);
        assert!(card_rows(&review, normal, cx).len() > 3);
        assert!(
            cx.debug_bounds(selector(format!("review-show-diff-{normal}")))
                .is_none()
        );
    }

    #[gpui::test]
    fn show_diff_fills_in_the_sample_lines_at_once_and_the_tag_stays(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_merged(&workspace, cx);
        redraw(cx);

        click("review-show-diff-0", cx);

        let rows = card_rows(&review, 0, cx);
        let (unfolded, counts) = workspace.read_with(cx, |workspace, _| {
            let file = workspace
                .data
                .task_diff(TaskId(0), ReviewSource::Merged)
                .and_then(|diff| diff.files.first().cloned());

            (
                file.as_ref()
                    .map(|file| (file.fold, !file.hunks.is_empty())),
                file.map(|file| (file.additions, file.deletions)),
            )
        });
        assert!(rows.len() > 100, "{} rows", rows.len());
        assert_eq!(unfolded, Some((Some(Fold::Lock), true)));
        assert_eq!(counts, Some((1_690, 312)));
        assert!(cx.debug_bounds("review-fold-0").is_some(), "the tag went");
        assert!(
            cx.debug_bounds("review-show-diff-0").is_none(),
            "the button stayed"
        );
    }

    #[gpui::test]
    fn j_and_k_step_over_folded_files_and_v_marks_them_viewed(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_merged(&workspace, cx);
        let first = review.read_with(cx, |review, _| review.selected_file());

        cx.simulate_keystrokes("j");
        let second = review.read_with(cx, |review, _| review.selected_file());
        cx.simulate_keystrokes("k");
        let back = review.read_with(cx, |review, _| review.selected_file());
        cx.simulate_keystrokes("v");
        let viewed = review.read_with(cx, |review, _| review.is_file_viewed(0));

        assert_eq!((first, second, back), (Some(0), Some(1), Some(0)));
        assert!(viewed, "v did not mark the folded file");
    }

    /// A key press that also lets go, which is what turns Enter on a button into a click.
    fn press_enter(cx: &mut VisualTestContext) {
        cx.simulate_keystrokes("enter");

        if let Ok(keystroke) = gpui::Keystroke::parse("enter") {
            cx.simulate_event(gpui::KeyUpEvent { keystroke });
        }
    }

    #[gpui::test]
    fn enter_on_show_diff_keeps_the_keyboard_in_the_body_on_that_file(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_merged(&workspace, cx);
        review.update(cx, |review, cx| review.select_file(2, cx));
        redraw(cx);
        review.update(cx, |review, cx| {
            review.scroll_to_file(0);
            cx.notify();
        });
        redraw(cx);
        let center = cx
            .debug_bounds("review-show-diff-0")
            .map(|bounds| bounds.center());
        assert!(center.is_some(), "the button is not on screen");
        cx.simulate_mouse_down(
            center.unwrap_or_default(),
            MouseButton::Left,
            Modifiers::none(),
        );
        redraw(cx);
        let before = review.read_with(cx, |review, _| review.selected_file());

        press_enter(cx);
        redraw(cx);
        let loaded = card_rows(&review, 0, cx).len() > 100;
        let in_body = review.read_with(cx, |review, _| review.body_focus().clone());
        let focused = cx.update(|window, _| in_body.is_focused(window));
        let selected = review.read_with(cx, |review, _| review.selected_file());
        cx.simulate_keystrokes("j");
        let next = review.read_with(cx, |review, _| review.selected_file());

        assert_eq!(before, Some(2));
        assert!(loaded, "Enter did not load the file");
        assert!(focused, "focus did not go to the body");
        assert_eq!(selected, Some(0), "the selection left the file");
        assert_eq!(next, Some(1), "j did not move on from the file");
    }

    #[gpui::test]
    fn loading_the_lines_does_not_reset_viewed(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_merged(&workspace, cx);
        review.update(cx, |review, cx| review.toggle_viewed(0, cx));
        redraw(cx);
        let before = review.read_with(cx, |review, _| review.is_file_viewed(0));

        click("review-show-diff-0", cx);

        let after = review.read_with(cx, |review, _| review.is_file_viewed(0));
        let digest = workspace.read_with(cx, |workspace, _| {
            workspace
                .data
                .task_diff(TaskId(0), ReviewSource::Merged)
                .and_then(|diff| diff.files.first().map(|file| file.digest))
        });
        assert!(before && after, "viewed was lost");
        assert_ne!(digest, Some(0));
    }

    fn comment_on_the_lock_file(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> usize {
        let comment = workspace.update(cx, |workspace, _| {
            let diff = workspace
                .data
                .task_diff(TaskId(0), ReviewSource::Merged)
                .cloned()
                .expect("the Merged diff");
            let file = sample_lines(&diff.files[0]);
            let at = first_changed_line(&file, 0).expect("a changed line");
            let anchor =
                crate::review_model::anchor_for(&file, at.hunk as usize, at.line as usize, at.side)
                    .expect("an anchor");
            let comment = ReviewComment {
                id: CommentId(90),
                task: swarm_protocol::TaskId(0),
                parent: None,
                source: ReviewSource::Merged,
                anchor: CommentAnchor::Line(anchor),
                body: "Is this bump needed?".to_owned(),
                state: swarm_protocol::CommentState::Sent,
                to: None,
                outdated: false,
                created_at: 1,
                sent_at: Some(2),
                delivered_at: Some(3),
            };
            let mut list = workspace.data.task_comments(TaskId(0)).to_vec();

            list.push(comment.clone());
            workspace.data.set_comments(swarm_protocol::TaskId(0), list);

            comment
        });
        workspace.update(cx, |_, cx| cx.notify());
        redraw(cx);

        comments_of(workspace, cx)
            .iter()
            .position(|other| other.id == comment.id)
            .expect("the comment is listed")
    }

    #[gpui::test]
    fn threads_on_a_folded_file_are_counted_but_not_placed_or_outdated_until_it_loads(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = setup(cx);
        let review = open_merged(&workspace, cx);
        let root = comment_on_the_lock_file(&workspace, cx);
        redraw(cx);

        let place_of = |review: &Entity<ReviewView>, cx: &VisualTestContext| {
            review.read_with(cx, |review, _| {
                review
                    .thread_places()
                    .into_iter()
                    .find(|(index, ..)| *index == root)
                    .map(|(_, place, _)| place)
            })
        };
        let before = place_of(&review, cx);
        let counted = review.read_with(cx, |review, _| review.open_count(0));
        let thread_rows = card_rows(&review, 0, cx)
            .iter()
            .filter(|row| matches!(row, Row::Thread { .. }))
            .count();
        let header_count = cx.debug_bounds("review-folded-comments-0").is_some();

        click("review-show-diff-0", cx);
        let after = place_of(&review, cx);
        let placed_rows = card_rows(&review, 0, cx)
            .iter()
            .filter(|row| matches!(row, Row::Thread { .. }))
            .count();

        assert_eq!(before, Some(Place::Folded));
        assert_eq!(counted, 1, "the badge lost the thread");
        assert_eq!(thread_rows, 0);
        assert!(header_count, "the header lost the count");
        assert!(matches!(after, Some(Place::Line { .. })), "{after:?}");
        assert_eq!(placed_rows, 1);
    }

    #[gpui::test]
    fn a_file_in_the_changes_panel_opens_review_at_that_file(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);

        workspace.update(cx, |workspace, cx| {
            workspace.open_changed_file(
                PathBuf::from("/work/swarm/terminal-renderer"),
                PathBuf::from("crates/swarm-ui/src/theme.rs"),
                cx,
            );
        });
        redraw(cx);

        let review = workspace.read_with(cx, |workspace, _| workspace.review.clone());
        let path = review.read_with(cx, |review, _| {
            review
                .selected_file()
                .and_then(|file| review.diff().and_then(|diff| diff.files.get(file)))
                .map(|file| file.path.clone())
        });
        let view = workspace.read_with(cx, |workspace, _| workspace.view);

        assert_eq!(view, View::Review);
        assert_eq!(path, Some(PathBuf::from("crates/swarm-ui/src/theme.rs")));
    }

    #[gpui::test]
    fn the_review_view_names_its_controls(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        open_review(&workspace, cx);

        for selector in [
            "review-source",
            "review-style",
            "review-approve",
            "review-nav-file-0",
        ] {
            assert!(cx.debug_bounds(selector).is_some(), "{selector}");
        }
    }

    #[gpui::test]
    fn a_narrow_header_cuts_the_branch_but_never_the_counts(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        workspace.update(cx, |workspace, cx| {
            workspace.set_review_source(ReviewSource::Merged, cx);
        });
        open_review(&workspace, cx);
        let pending = count_comments(&comments_of(&workspace, cx)).pending;

        cx.simulate_resize(gpui::size(px(2800.), px(800.)));
        redraw(cx);
        let wide = (
            cx.debug_bounds("review-place")
                .map(|bounds| bounds.size.width),
            cx.debug_bounds("review-counts")
                .map(|bounds| bounds.size.width),
        );
        let follows = cx
            .debug_bounds("review-place")
            .zip(cx.debug_bounds("review-counts"))
            .map(|(place, counts)| counts.left() - place.right());
        assert!(
            follows.is_some_and(|gap| gap < px(16.)),
            "the counts sit away from the place: {follows:?}"
        );

        for width in [1330., 1280.] {
            cx.simulate_resize(gpui::size(px(width), px(800.)));
            redraw(cx);
            let place = cx.debug_bounds("review-place");
            let counts = cx.debug_bounds("review-counts");
            let source = cx.debug_bounds("review-source");
            let request = cx.debug_bounds("review-request-changes");
            let approve = cx.debug_bounds("review-approve");

            let (Some(place), Some(counts), Some(source), Some(_), Some(approve)) =
                (place, counts, source, request, approve)
            else {
                panic!("the header is missing a part at {width} px");
            };

            assert!(pending > 0, "Request changes shows its count");
            assert!(
                Some(place.size.width) < wide.0,
                "the branch was not cut at {width} px"
            );
            assert_eq!(Some(counts.size.width), wide.1, "the counts shrank");
            assert!(place.right() <= counts.left(), "{place:?} {counts:?}");
            assert!(counts.right() <= source.left(), "{counts:?} {source:?}");
            assert!(approve.right() <= px(width), "{approve:?}");
        }
    }

    #[gpui::test]
    fn the_viewed_mark_survives_a_source_switch_unless_the_file_changed(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        workspace.update(cx, |workspace, cx| {
            workspace.set_review_source(ReviewSource::Live, cx);
        });
        redraw(cx);

        review.update(cx, |review, cx| review.toggle_viewed(0, cx));
        workspace.update(cx, |workspace, cx| {
            workspace.set_review_source(ReviewSource::Merged, cx);
        });
        redraw(cx);
        let merged = review.read_with(cx, |review, _| review.is_file_viewed(0));
        workspace.update(cx, |workspace, cx| {
            workspace.set_review_source(ReviewSource::Live, cx);
        });
        redraw(cx);
        let back = review.read_with(cx, |review, _| review.is_file_viewed(0));

        workspace.update(cx, |workspace, cx| {
            workspace.set_review_source(ReviewSource::Merged, cx);
        });
        redraw(cx);
        change_first_file(&workspace, cx);
        workspace.update(cx, |workspace, cx| {
            workspace.set_review_source(ReviewSource::Live, cx);
        });
        redraw(cx);
        let changed = review.read_with(cx, |review, _| review.is_file_viewed(0));

        assert!(!merged);
        assert!(back, "the mark was lost while the file was not shown");
        assert!(!changed, "a changed file kept its mark");
    }

    #[gpui::test]
    fn no_newline_rows_a_mode_tag_and_a_too_large_note_show(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        workspace.update(cx, |workspace, _| {
            let key = (swarm_protocol::TaskId(0), ReviewSource::Live);
            let mut diff = sample_diff(
                swarm_protocol::TaskId(0),
                ReviewSource::Live,
                [swarm_protocol::AgentId(1); 3],
            );
            let last = diff.files.len() - 1;
            diff.files[last].hunks.clear();
            diff.files[last].truncated = true;
            workspace.data.diffs.insert(key, Rc::new(diff));
        });
        let review = open_review(&workspace, cx);

        let unified = review.read_with(cx, |review, _| review.rows().to_vec());
        let diff = workspace.read_with(cx, |workspace, _| {
            workspace
                .data
                .diffs
                .get(&(swarm_protocol::TaskId(0), ReviewSource::Live))
                .cloned()
        });
        let no_newline = |rows: &[Row]| {
            rows.iter()
                .filter(|row| match (row, &diff) {
                    (
                        Row::Line {
                            file, hunk, line, ..
                        },
                        Some(diff),
                    ) => hunk_line(diff, *file, *hunk, *line)
                        .is_some_and(|line| line.kind == DiffLineKind::NoNewline),
                    _ => false,
                })
                .count()
        };
        let tag = cx.debug_bounds("review-mode-0").is_some();
        review.update(cx, |review, cx| review.set_style(DiffStyle::Split, cx));
        redraw(cx);

        assert!(no_newline(&unified) >= 1);
        assert!(tag, "the mode tag is missing");
        assert!(unified.iter().any(|row| matches!(
            row,
            Row::Note {
                note: Note::TooLarge,
                ..
            }
        )));
    }

    fn comments_of(workspace: &Entity<Workspace>, cx: &VisualTestContext) -> Vec<ReviewComment> {
        workspace.read_with(cx, |workspace, _| {
            workspace.data.task_comments(TaskId(0)).to_vec()
        })
    }

    /// Shows a source with the files, also on Merged where a story would open.
    fn use_source(workspace: &Entity<Workspace>, source: ReviewSource, cx: &mut VisualTestContext) {
        pick_source(workspace, source, cx);

        let review = open_review(workspace, cx);
        review.update(cx, |review, cx| review.story_set_mode(Mode::Files, cx));
        redraw(cx);
    }

    fn pick_source(
        workspace: &Entity<Workspace>,
        source: ReviewSource,
        cx: &mut VisualTestContext,
    ) {
        workspace.update(cx, |workspace, cx| workspace.set_review_source(source, cx));
        redraw(cx);
    }

    fn first_line_row(review: &Entity<ReviewView>, cx: &VisualTestContext) -> usize {
        review.read_with(cx, |review, _| {
            review
                .rows()
                .iter()
                .position(|row| matches!(row, Row::Line { new, .. } if *new > 0))
                .unwrap_or(0)
        })
    }

    #[gpui::test]
    fn live_comments_sit_on_their_lines_and_the_outdated_one_at_the_top(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);

        let places = review.read_with(cx, |review, _| review.thread_places());
        let rows = review.read_with(cx, |review, _| review.rows().to_vec());

        let on_lines = places
            .iter()
            .filter(|(_, place, _)| matches!(place, Place::Line { .. }))
            .count();
        let at_top = places
            .iter()
            .filter(|(_, place, _)| *place == Place::Top)
            .count();
        let threads = rows
            .iter()
            .filter(|row| matches!(row, Row::Thread { .. }))
            .count();
        assert_eq!((on_lines, at_top, threads), (2, 1, 3));
    }

    #[gpui::test]
    fn a_resolved_thread_is_folded_until_it_is_opened(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        let grid = workspace.read_with(cx, |workspace, _| {
            workspace
                .data
                .task_diff(TaskId(0), ReviewSource::Live)
                .and_then(|diff| {
                    diff.files
                        .iter()
                        .position(|file| file.path.ends_with("benches/grid.rs"))
                })
                .unwrap_or(0)
        });

        review.update(cx, |review, cx| review.select_file(grid, cx));
        redraw(cx);
        let folded = review.read_with(cx, |review, _| review.is_folded(CommentId(5)));
        click("comment-folded-5", cx);
        let opened = review.read_with(cx, |review, _| review.is_folded(CommentId(5)));

        assert!(folded && !opened);
        assert!(cx.debug_bounds("comment-thread-5").is_some());
    }

    #[gpui::test]
    fn the_nav_counts_open_comments_per_file(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);

        let counts: Vec<u32> = review.read_with(cx, |review, _| {
            (0..11).map(|file| review.open_count(file)).collect()
        });

        assert_eq!(
            counts.iter().sum::<u32>(),
            2,
            "the resolved thread is not open"
        );
    }

    #[gpui::test]
    fn merged_has_request_changes_and_live_does_not(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        open_review(&workspace, cx);

        let live = cx.debug_bounds("review-request-changes").is_some();
        use_source(&workspace, ReviewSource::Merged, cx);
        let merged = cx.debug_bounds("review-request-changes").is_some();

        assert!(!live && merged);
        assert_eq!(comments::submit_label(ReviewSource::Live), "Comment");
        assert_eq!(comments::submit_label(ReviewSource::Merged), "Add comment");
    }

    #[gpui::test]
    fn request_changes_sends_the_pending_comments_and_then_approve_works(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        use_source(&workspace, ReviewSource::Merged, cx);
        open_review(&workspace, cx);

        click("review-approve", cx);
        let blocked = approve_state(&workspace, cx);
        click("review-request-changes", cx);
        let counts = count_comments(&comments_of(&workspace, cx));
        click("review-approve", cx);

        assert_eq!(blocked, None, "Approve waits while comments are pending");
        assert_eq!(counts.pending, 0);
        assert_eq!(approve_state(&workspace, cx), Some(0x22));
    }

    #[gpui::test]
    fn comment_events_change_and_delete_comments(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        let mut changed = comments_of(&workspace, cx)[0].clone();
        changed.state = swarm_protocol::CommentState::Resolved;
        let id = changed.id;
        let before = comments_of(&workspace, cx).len();

        workspace.update(cx, |workspace, cx| {
            workspace.comment_event(&CommentEvent::Changed(Box::new(changed)), cx);
        });
        redraw(cx);
        let folded = review.read_with(cx, |review, _| review.is_folded(id));
        workspace.update(cx, |workspace, cx| {
            workspace.comment_event(
                &CommentEvent::Deleted {
                    task: swarm_protocol::TaskId(0),
                    id,
                },
                cx,
            );
        });
        redraw(cx);

        assert!(folded);
        assert_eq!(comments_of(&workspace, cx).len(), before - 1);
    }

    #[gpui::test]
    fn the_status_bar_counts_comments_only_in_review(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        redraw(cx);
        let outside = cx.debug_bounds("comment-counts").is_some();

        open_review(&workspace, cx);

        assert!(!outside);
        assert!(cx.debug_bounds("comment-counts").is_some());
    }

    #[gpui::test]
    fn the_arrows_move_the_line_cursor(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);

        let none = review.read_with(cx, |review, _| review.cursor_pos());
        cx.simulate_keystrokes("down");
        let first = review.read_with(cx, |review, _| review.cursor_pos());
        cx.simulate_keystrokes("down");
        let second = review.read_with(cx, |review, _| review.cursor_pos());
        cx.simulate_keystrokes("up");
        let back = review.read_with(cx, |review, _| review.cursor_pos());

        assert!(none.is_none());
        assert!(first.is_some() && second.is_some());
        assert_ne!(first, second);
        assert_eq!(first, back);
    }

    #[gpui::test]
    fn the_cursor_stays_on_its_side_in_split(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        review.update(cx, |review, cx| review.set_style(DiffStyle::Split, cx));
        redraw(cx);

        cx.simulate_keystrokes("down down");
        let side = review.read_with(cx, |review, _| review.cursor_pos().map(|pos| pos.side));
        cx.simulate_keystrokes("down");
        let after = review.read_with(cx, |review, _| review.cursor_pos().map(|pos| pos.side));

        assert!(side.is_some());
        assert_eq!(side, after);
    }

    #[gpui::test]
    fn a_line_number_sets_the_cursor_and_the_plus_opens_the_box(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        let row = first_line_row(&review, cx);

        click(Box::leak(format!("review-new-{row}").into_boxed_str()), cx);
        let cursor = review.read_with(cx, |review, _| review.cursor_pos());
        click(Box::leak(format!("review-add-{row}").into_boxed_str()), cx);
        let open = review.read_with(cx, |review, _| review.composer_is_open());

        assert!(cursor.is_some());
        assert!(open);
        assert!(cx.debug_bounds("comment-composer").is_some());
    }

    #[gpui::test]
    fn c_opens_the_box_and_plain_keys_type_instead_of_firing(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        let file = review.read_with(cx, |review, _| review.selected_file());

        cx.simulate_keystrokes("c");
        redraw(cx);
        let open = review.read_with(cx, |review, _| review.composer_is_open());
        cx.simulate_input("jkvc");
        let (text, viewed, now) = review.read_with(cx, |review, cx| {
            (
                review.composer_text(cx),
                review.viewed_count(),
                review.selected_file(),
            )
        });

        assert!(open);
        assert_eq!(text, "jkvc");
        assert_eq!(viewed, 0);
        assert_eq!(file, now);
    }

    #[gpui::test]
    fn escape_cancels_and_cmd_enter_adds_a_live_comment_at_once(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        let before = comments_of(&workspace, cx).len();

        cx.simulate_keystrokes("c");
        redraw(cx);
        cx.simulate_keystrokes("escape");
        let cancelled = !review.read_with(cx, |review, _| review.composer_is_open());

        cx.simulate_keystrokes("c");
        redraw(cx);
        cx.simulate_input("Rename this");
        cx.simulate_keystrokes("cmd-enter");
        cx.run_until_parked();
        redraw(cx);
        let added = comments_of(&workspace, cx);
        let closed = !review.read_with(cx, |review, _| review.composer_is_open());

        assert!(cancelled && closed);
        assert_eq!(added.len(), before + 1);
        let new = added
            .last()
            .map(|comment| (comment.body.clone(), comment.state));
        assert_eq!(
            new,
            Some(("Rename this".to_owned(), swarm_protocol::CommentState::Sent))
        );
    }

    #[gpui::test]
    fn a_merged_comment_waits_as_pending(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        use_source(&workspace, ReviewSource::Merged, cx);
        open_review(&workspace, cx);
        let before = count_comments(&comments_of(&workspace, cx)).pending;

        cx.simulate_keystrokes("j");
        cx.simulate_keystrokes("c");
        redraw(cx);
        cx.simulate_input("Why");
        click("comment-submit", cx);
        cx.run_until_parked();

        let after = count_comments(&comments_of(&workspace, cx)).pending;
        assert_eq!(after, before + 1);
    }

    #[gpui::test]
    fn a_body_over_the_limit_is_refused_in_the_app(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        let before = comments_of(&workspace, cx).len();

        cx.simulate_keystrokes("c");
        redraw(cx);
        let area = review.read_with(cx, |review, _| review.composer_input().clone());
        area.update(cx, |area, cx| {
            area.set_text("x".repeat(swarm_protocol::COMMENT_BYTES + 1), cx);
        });
        cx.simulate_keystrokes("cmd-enter");
        cx.run_until_parked();

        let error = review.read_with(cx, |review, _| review.composer_error());
        assert!(error.is_some());
        assert_eq!(comments_of(&workspace, cx).len(), before);
    }

    #[gpui::test]
    fn an_unsent_draft_survives_a_file_switch_and_a_move_to_another_line(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);

        cx.simulate_keystrokes("c");
        redraw(cx);
        let first = review.read_with(cx, |review, _| review.cursor_pos());
        cx.simulate_input("draft one");
        review.update(cx, |review, cx| review.select_file(3, cx));
        redraw(cx);
        let still_open = review.read_with(cx, |review, _| review.composer_is_open());

        let moved = first.map(|pos| LinePos {
            line: pos.line + 1,
            ..pos
        });
        if let Some(pos) = moved {
            review.update(cx, |review, cx| review.open_composer(pos, cx));
        }
        let other = review.read_with(cx, ReviewView::composer_text);
        if let Some(pos) = first {
            review.update(cx, |review, cx| review.open_composer(pos, cx));
        }
        let restored = review.read_with(cx, ReviewView::composer_text);
        review.update(cx, ReviewView::cancel_composer);
        if let Some(pos) = first {
            review.update(cx, |review, cx| review.open_composer(pos, cx));
        }
        let after_cancel = review.read_with(cx, ReviewView::composer_text);

        assert!(still_open);
        assert_eq!(other, "");
        assert_eq!(restored, "draft one");
        assert_eq!(after_cancel, "");
    }

    #[gpui::test]
    fn a_reply_goes_under_its_thread_and_a_pending_one_can_be_deleted(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        use_source(&workspace, ReviewSource::Merged, cx);
        let review = open_review(&workspace, cx);
        let before = comments_of(&workspace, cx).len();

        review.update(cx, |review, cx| {
            review.reply_for_test("Thanks", CommentId(1), cx);
        });
        cx.run_until_parked();
        let replied = comments_of(&workspace, cx);
        workspace.update(cx, |workspace, cx| {
            workspace.delete_review_comment(swarm_protocol::TaskId(0), CommentId(1), cx);
        });
        cx.run_until_parked();

        assert_eq!(replied.len(), before + 1);
        assert_eq!(replied.last().and_then(|c| c.parent), Some(CommentId(1)));
        assert!(
            comments_of(&workspace, cx)
                .iter()
                .all(|comment| comment.id != CommentId(1) && comment.parent != Some(CommentId(1)))
        );
    }

    fn live_pos(workspace: &Entity<Workspace>, cx: &VisualTestContext) -> LinePos {
        workspace.read_with(cx, |workspace, _| {
            workspace
                .data
                .task_diff(TaskId(0), ReviewSource::Live)
                .and_then(|diff| {
                    diff.files
                        .first()
                        .and_then(|file| first_changed_line(file, 0))
                })
                .expect("the first Live file has a changed line")
        })
    }

    /// Stores a new Live diff after `edit` changed the first file.
    fn edit_first_live_file(
        workspace: &Entity<Workspace>,
        edit: impl FnOnce(&mut FileDiff),
        cx: &mut VisualTestContext,
    ) {
        workspace.update(cx, |workspace, cx| {
            let key = (swarm_protocol::TaskId(0), ReviewSource::Live);
            if let Some(diff) = workspace.data.diffs.get_mut(&key) {
                let mut changed = (**diff).clone();

                changed.fingerprint += 1;
                edit(&mut changed.files[0]);
                *diff = Rc::new(changed);
            }
            cx.notify();
        });
        redraw(cx);
    }

    fn context_lines(count: usize) -> Vec<DiffLine> {
        (0..count)
            .map(|n| DiffLine {
                kind: DiffLineKind::Context,
                text: format!("inserted {n}"),
            })
            .collect()
    }

    fn composer_focused(review: &Entity<ReviewView>, cx: &mut VisualTestContext) -> bool {
        let handle = review.read_with(cx, |review, cx| review.composer_input().focus_handle(cx));

        cx.update(|window, _| handle.is_focused(window))
    }

    /// The row index of the box, and the line row it sits under.
    fn composer_under(review: &Entity<ReviewView>, cx: &VisualTestContext) -> Option<(usize, Row)> {
        review.read_with(cx, |review, _| {
            let rows = review.rows();
            let at = rows
                .iter()
                .position(|row| matches!(row, Row::Composer { .. }))?;
            let above = rows[..at]
                .iter()
                .rposition(|row| !matches!(row, Row::Thread { .. }))?;

            Some((at, rows[above]))
        })
    }

    #[gpui::test]
    fn the_comment_box_follows_its_line_when_a_live_diff_moves_it(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        use_source(&workspace, ReviewSource::Live, cx);
        let pos = live_pos(&workspace, cx);

        review.update(cx, |review, cx| review.open_composer(pos, cx));
        redraw(cx);
        cx.simulate_input("keep me");
        let before = review.read_with(cx, |review, _| review.composer_line());

        edit_first_live_file(
            &workspace,
            |file| {
                let top = &mut file.hunks[0].lines;
                top.splice(0..0, context_lines(3));
            },
            cx,
        );
        let after = review.read_with(cx, |review, _| review.composer_line());
        let at = review.read_with(cx, |review, _| review.composer_at());
        let under = composer_under(&review, cx);

        assert_eq!(after, before.map(|line| line + 3));
        assert_eq!(
            at,
            Some(ComposerAt::Line(LinePos {
                line: pos.line + 3,
                ..pos
            }))
        );
        assert!(matches!(
            under,
            Some((_, Row::Line { line, .. })) if line == pos.line + 3
        ));
        assert_eq!(review.read_with(cx, ReviewView::composer_text), "keep me");
        assert!(composer_focused(&review, cx), "the box lost focus");
        cx.simulate_input("!");
        assert_eq!(review.read_with(cx, ReviewView::composer_text), "keep me!");
    }

    #[gpui::test]
    fn a_comment_box_whose_line_is_gone_waits_at_the_top_with_its_text(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        use_source(&workspace, ReviewSource::Live, cx);
        let pos = live_pos(&workspace, cx);
        let original = workspace.read_with(cx, |workspace, _| {
            workspace
                .data
                .task_diff(TaskId(0), ReviewSource::Live)
                .map(|diff| diff.files[0].hunks.clone())
                .unwrap_or_default()
        });

        review.update(cx, |review, cx| review.open_composer(pos, cx));
        redraw(cx);
        cx.simulate_input("do not lose me");

        let removed = pos.line as usize;
        edit_first_live_file(
            &workspace,
            |file| {
                file.hunks[0].lines[removed].text = "something else entirely".into();
            },
            cx,
        );
        let at = review.read_with(cx, |review, _| review.composer_at());
        let under = composer_under(&review, cx);

        assert_eq!(at, Some(ComposerAt::Top { file: 0 }));
        assert!(
            matches!(under, Some((_, Row::Header { file: 0 }))),
            "the box sits right under the card header: {under:?}"
        );
        assert!(review.read_with(cx, |review, _| review.composer_is_open()));
        assert_eq!(
            review.read_with(cx, ReviewView::composer_text),
            "do not lose me"
        );
        assert!(composer_focused(&review, cx), "the box lost focus");
        review.update(cx, |review, cx| review.select_file(0, cx));
        redraw(cx);
        let tagged = cx.debug_bounds("comment-composer-outdated").is_some();

        edit_first_live_file(&workspace, |file| file.hunks = original.clone(), cx);
        let back = review.read_with(cx, |review, _| review.composer_at());
        let still_tagged = cx.debug_bounds("comment-composer-outdated").is_some();

        assert!(tagged, "the box shows no Outdated tag");
        assert_eq!(back, Some(ComposerAt::Line(pos)));
        assert!(!still_tagged, "the tag stayed after the line came back");
    }

    #[gpui::test]
    fn a_comment_sent_from_one_line_does_not_close_the_box_of_another(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        use_source(&workspace, ReviewSource::Merged, cx);
        review.update(cx, ReviewView::next_file);
        let first = review.read_with(cx, |review, _| review.selected_file());
        let pos = workspace.read_with(cx, |workspace, _| {
            workspace
                .data
                .task_diff(TaskId(0), ReviewSource::Merged)
                .and_then(|diff| {
                    first
                        .and_then(|file| diff.files.get(file).map(|data| (file, data)))
                        .and_then(|(file, data)| first_changed_line(data, file))
                })
                .expect("the selected file has a changed line")
        });
        let other = LinePos {
            line: pos.line + 1,
            ..pos
        };

        review.update(cx, |review, cx| review.open_composer(pos, cx));
        redraw(cx);
        let first_line = review.read_with(cx, |review, _| review.composer_line());
        let area = review.read_with(cx, |review, _| review.composer_input().clone());
        area.update(cx, |area, cx| area.set_text("first", cx));
        review.update(cx, |review, cx| {
            review.submit_composer_for_test(cx);
            review.open_composer(other, cx);
        });
        area.update(cx, |area, cx| area.set_text("second", cx));
        let sending_while_away = review.read_with(cx, |review, _| review.composer_sending());
        cx.run_until_parked();

        let (line, text, error) = review.read_with(cx, |review, cx| {
            (
                review.composer_line(),
                review.composer_text(cx),
                review.composer_error(),
            )
        });
        let parked = review.read_with(cx, |review, _| review.draft_text(pos));
        review.update(cx, |review, cx| review.open_composer(pos, cx));
        let reopened = review.read_with(cx, ReviewView::composer_text);

        assert!(!sending_while_away, "the other line is not sending");
        assert!(line.is_some() && line != first_line, "the other box closed");
        assert!(review.read_with(cx, |review, _| review.composer_is_open()));
        assert_eq!(text, "second", "the answer touched the other box");
        assert_eq!(error, None);
        assert_eq!(parked, None, "sent text was parked as a draft");
        assert_eq!(reopened, "", "sent text came back");
    }

    #[gpui::test]
    fn a_failed_comment_comes_back_with_its_text_and_leaves_the_other_box_alone(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        use_source(&workspace, ReviewSource::Live, cx);
        workspace.update(cx, |workspace, _| {
            workspace.source = crate::workspace::DataSource::Connecting;
        });
        let pos = live_pos(&workspace, cx);
        let other = LinePos {
            line: pos.line + 1,
            ..pos
        };

        review.update(cx, |review, cx| review.open_composer(pos, cx));
        redraw(cx);
        let area = review.read_with(cx, |review, _| review.composer_input().clone());
        area.update(cx, |area, cx| area.set_text("first", cx));
        review.update(cx, |review, cx| {
            review.submit_composer_for_test(cx);
            review.open_composer(other, cx);
        });
        cx.run_until_parked();

        let (text, error, sending) = review.read_with(cx, |review, cx| {
            (
                review.composer_text(cx),
                review.composer_error(),
                review.composer_sending(),
            )
        });
        review.update(cx, |review, cx| review.open_composer(pos, cx));
        let (back, back_error, back_sending) = review.read_with(cx, |review, cx| {
            (
                review.composer_text(cx),
                review.composer_error(),
                review.composer_sending(),
            )
        });

        assert_eq!((text.as_ref(), error, sending), ("", None, false));
        assert_eq!(back, "first");
        assert_eq!(back_error.as_deref(), Some("Not connected"));
        assert!(!back_sending);
    }

    #[gpui::test]
    fn a_reply_is_sent_once_and_its_field_waits_for_the_answer(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        use_source(&workspace, ReviewSource::Merged, cx);
        let review = open_review(&workspace, cx);
        let before = comments_of(&workspace, cx).len();
        let root = CommentId(1);

        let input = review.update(cx, |review, cx| review.reply_input_for_test(root, cx));
        input.update(cx, |input, cx| input.set_text("Thanks", cx));
        review.update(cx, |review, cx| {
            review.submit_reply(root, cx);
            review.submit_reply(root, cx);
        });
        let sending = review.read_with(cx, |review, _| review.reply_sending(root));
        cx.run_until_parked();

        let (waiting, text) = (
            review.read_with(cx, |review, _| review.reply_sending(root)),
            input.read_with(cx, |input, _| input.text()),
        );

        assert!(sending);
        assert_eq!(comments_of(&workspace, cx).len(), before + 1, "sent twice");
        assert!(!waiting);
        assert_eq!(text, "", "the sent text stayed in the field");
    }

    #[gpui::test]
    fn a_failed_reply_keeps_its_text_and_can_be_sent_again(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        use_source(&workspace, ReviewSource::Merged, cx);
        let review = open_review(&workspace, cx);
        let before = comments_of(&workspace, cx).len();
        let root = CommentId(1);
        workspace.update(cx, |workspace, _| {
            workspace.source = crate::workspace::DataSource::Connecting;
        });

        let input = review.update(cx, |review, cx| review.reply_input_for_test(root, cx));
        input.update(cx, |input, cx| input.set_text("Thanks", cx));
        review.update(cx, |review, cx| review.submit_reply(root, cx));
        cx.run_until_parked();

        let (waiting, text, error) = (
            review.read_with(cx, |review, _| review.reply_sending(root)),
            input.read_with(cx, |input, _| input.text()),
            review.read_with(cx, |review, _| review.card_error(root)),
        );

        assert!(!waiting);
        assert_eq!(text, "Thanks");
        assert_eq!(error.as_deref(), Some("Not connected"));
        assert_eq!(comments_of(&workspace, cx).len(), before);
    }

    #[gpui::test]
    fn deleting_or_resolving_a_thread_leaves_its_reply_text_alone(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        use_source(&workspace, ReviewSource::Live, cx);
        let review = open_review(&workspace, cx);
        let root = CommentId(3);

        let input = review.update(cx, |review, cx| review.reply_input_for_test(root, cx));
        input.update(cx, |input, cx| input.set_text("half a reply", cx));
        workspace.update(cx, |workspace, cx| {
            workspace.resolve_review_comment(swarm_protocol::TaskId(0), root, true, cx);
        });
        cx.run_until_parked();

        assert_eq!(input.read_with(cx, |input, _| input.text()), "half a reply");
    }

    #[gpui::test]
    fn one_tasks_request_changes_does_not_block_another_task(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        use_source(&workspace, ReviewSource::Merged, cx);
        open_review(&workspace, cx);
        let active = workspace.read_with(cx, |workspace, _| workspace.active_task);
        let pending = |cx: &VisualTestContext| count_comments(&comments_of(&workspace, cx)).pending;

        workspace.update(cx, |workspace, cx| {
            workspace.review_requesting.insert(active);
            workspace.request_review_changes(cx);
        });
        let own_in_flight = pending(cx);
        workspace.update(cx, |workspace, cx| {
            workspace.review_requesting.clear();
            workspace.review_requesting.insert(TaskId(99));
            workspace.request_review_changes(cx);
        });

        assert!(own_in_flight > 0, "a second request went out for the task");
        assert_eq!(pending(cx), 0, "another task's request blocked this one");
    }

    #[gpui::test]
    fn one_tasks_approval_does_not_block_another_task(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        use_source(&workspace, ReviewSource::Merged, cx);
        open_review(&workspace, cx);
        click("review-request-changes", cx);
        workspace.update(cx, |workspace, _| {
            workspace.review_approving.insert(TaskId(99));
        });

        click("review-approve", cx);

        assert_eq!(approve_state(&workspace, cx), Some(0x22));
    }

    #[gpui::test]
    fn a_comment_of_the_limit_goes_through_and_one_byte_more_does_not(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        let before = comments_of(&workspace, cx).len();
        let limit = swarm_protocol::COMMENT_BYTES;

        cx.simulate_keystrokes("c");
        redraw(cx);
        let area = review.read_with(cx, |review, _| review.composer_input().clone());
        area.update(cx, |area, cx| area.set_text("x".repeat(limit + 1), cx));
        cx.simulate_keystrokes("cmd-enter");
        cx.run_until_parked();
        let refused = review.read_with(cx, |review, _| review.composer_error());
        let unchanged = comments_of(&workspace, cx).len();

        area.update(cx, |area, cx| area.set_text("x".repeat(limit), cx));
        cx.simulate_keystrokes("cmd-enter");
        cx.run_until_parked();

        assert_eq!(limit, 16 << 10);
        assert_eq!(refused.as_deref(), Some("Comment is too long"));
        assert_eq!(unchanged, before);
        assert_eq!(comments_of(&workspace, cx).len(), before + 1);
    }

    #[gpui::test]
    fn a_reply_over_the_limit_is_refused_in_the_app(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        use_source(&workspace, ReviewSource::Merged, cx);
        let review = open_review(&workspace, cx);
        let before = comments_of(&workspace, cx).len();
        let root = CommentId(1);

        review.update(cx, |review, cx| {
            review.reply_for_test(&"x".repeat(swarm_protocol::COMMENT_BYTES + 1), root, cx);
        });
        cx.run_until_parked();

        let error = review.read_with(cx, |review, _| review.card_error(root));
        assert_eq!(error.as_deref(), Some("Comment is too long"));
        assert_eq!(comments_of(&workspace, cx).len(), before);
    }

    /// Changes a comment as a daemon event would and draws the result.
    fn change_comment(
        workspace: &Entity<Workspace>,
        id: CommentId,
        change: impl FnOnce(&mut ReviewComment),
        cx: &mut VisualTestContext,
    ) {
        let mut comment = comments_of(workspace, cx)
            .into_iter()
            .find(|comment| comment.id == id)
            .expect("the sample has the comment");
        change(&mut comment);

        workspace.update(cx, |workspace, cx| {
            workspace.comment_event(&CommentEvent::Changed(Box::new(comment)), cx);
        });
        redraw(cx);
    }

    fn comment_state(
        workspace: &Entity<Workspace>,
        id: CommentId,
        cx: &VisualTestContext,
    ) -> swarm_protocol::CommentState {
        comments_of(workspace, cx)
            .into_iter()
            .find(|comment| comment.id == id)
            .map(|comment| comment.state)
            .expect("the sample has the comment")
    }

    fn focused(handle: &FocusHandle, cx: &mut VisualTestContext) -> bool {
        cx.update(|window, _| handle.is_focused(window))
    }

    /// The sample's sent Live thread, open on screen.
    fn thread_three(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Entity<ReviewView> {
        let review = open_review(workspace, cx);
        let file = review.read_with(cx, |review, _| review.file_of_thread(CommentId(3)));

        review.update(cx, |review, cx| review.select_file(file.unwrap_or(0), cx));
        redraw(cx);
        assert!(
            cx.debug_bounds("comment-thread-3").is_some(),
            "thread 3 is not on screen"
        );

        review
    }

    #[gpui::test]
    fn reply_opens_a_field_that_takes_focus_and_cancel_gives_focus_back(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = thread_three(&workspace, cx);
        let root = CommentId(3);
        let button = review.update(cx, |review, cx| review.reply_button_focus(root, cx));
        let input = review.update(cx, |review, cx| review.reply_input_for_test(root, cx));
        let field = input.read_with(cx, |_, cx| input.focus_handle(cx));
        let closed = cx.debug_bounds("comment-reply-3").is_none();

        click("comment-reply-open-3", cx);
        let (open, in_field) = (
            review.read_with(cx, |review, _| review.reply_is_open(root)),
            focused(&field, cx),
        );
        cx.simulate_input("jkvc");
        let typed = input.read_with(cx, |input, _| input.text());
        let viewed = review.read_with(cx, |review, _| review.viewed_count());
        let composer = review.read_with(cx, |review, _| review.composer_is_open());

        cx.simulate_keystrokes("escape");
        redraw(cx);
        let (open_after, text_after, on_button) = (
            review.read_with(cx, |review, _| review.reply_is_open(root)),
            input.read_with(cx, |input, _| input.text()),
            focused(&button, cx),
        );

        assert!(closed && cx.debug_bounds("comment-reply-3").is_none());
        assert!(open && in_field, "the field opens with focus in it");
        assert_eq!(typed, "jkvc", "plain keys type in the field");
        assert_eq!(viewed, 0);
        assert!(!composer);
        assert!(!open_after && !focused(&field, cx));
        assert_eq!(text_after, "");
        assert!(on_button, "focus did not go back to the Reply button");
    }

    #[gpui::test]
    fn the_cancel_button_closes_the_field_and_restores_focus(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = thread_three(&workspace, cx);
        let root = CommentId(3);
        let button = review.update(cx, |review, cx| review.reply_button_focus(root, cx));
        let before = comments_of(&workspace, cx).len();

        click("comment-reply-open-3", cx);
        cx.simulate_input("half a thought");
        click("comment-reply-cancel-3", cx);

        assert!(!review.read_with(cx, |review, _| review.reply_is_open(root)));
        assert!(cx.debug_bounds("comment-reply-3").is_none());
        assert!(focused(&button, cx));
        assert_eq!(
            comments_of(&workspace, cx).len(),
            before,
            "nothing was sent"
        );
        assert_eq!(
            review
                .update(cx, |review, cx| review.reply_input_for_test(root, cx))
                .read_with(cx, |input, _| input.text()),
            ""
        );
    }

    #[gpui::test]
    fn send_sends_a_reply_once_and_closes_the_field(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = thread_three(&workspace, cx);
        let root = CommentId(3);
        let button = review.update(cx, |review, cx| review.reply_button_focus(root, cx));
        let before = comments_of(&workspace, cx).len();

        click("comment-reply-open-3", cx);
        click("comment-reply-send-3", cx);
        let empty = comments_of(&workspace, cx).len();

        click("comment-reply-open-3", cx);
        cx.simulate_input("Thanks");
        review.update(cx, |review, cx| {
            review.submit_reply(root, cx);
            review.submit_reply(root, cx);
        });
        cx.run_until_parked();
        redraw(cx);
        let replies = comments_of(&workspace, cx);

        assert_eq!(empty, before, "an empty reply was sent");
        assert_eq!(replies.len(), before + 1, "sent twice or not at all");
        let reply = replies.last().expect("the reply");
        assert_eq!(reply.parent, Some(root));
        assert_eq!(reply.state, swarm_protocol::CommentState::Sent);
        assert!(!review.read_with(cx, |review, _| review.reply_is_open(root)));
        assert!(focused(&button, cx), "focus did not go back to Reply");

        click("comment-reply-open-3", cx);
        cx.simulate_input("Again");
        click("comment-reply-send-3", cx);
        cx.run_until_parked();
        redraw(cx);

        assert_eq!(comments_of(&workspace, cx).len(), before + 2);
        assert!(focused(&button, cx));
    }

    #[gpui::test]
    fn a_reply_that_succeeds_leaves_focus_where_the_user_moved_it(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = thread_three(&workspace, cx);
        let root = CommentId(3);
        let button = review.update(cx, |review, cx| review.reply_button_focus(root, cx));
        let elsewhere = review.read_with(cx, |review, _| review.body_focus().clone());

        click("comment-reply-open-3", cx);
        cx.simulate_input("Thanks");
        review.update(cx, |review, cx| review.submit_reply(root, cx));
        cx.update(|window, cx| window.focus(&elsewhere, cx));
        cx.run_until_parked();
        redraw(cx);

        assert!(!review.read_with(cx, |review, _| review.reply_is_open(root)));
        assert!(focused(&elsewhere, cx), "the answer took focus away");
        assert!(!focused(&button, cx));
    }

    #[gpui::test]
    fn cmd_enter_sends_the_reply_from_the_field(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = thread_three(&workspace, cx);
        let before = comments_of(&workspace, cx).len();

        click("comment-reply-open-3", cx);
        cx.simulate_input("Thanks");
        cx.simulate_keystrokes("cmd-enter");
        cx.run_until_parked();
        redraw(cx);

        assert_eq!(comments_of(&workspace, cx).len(), before + 1);
        assert!(!review.read_with(cx, |review, _| review.reply_is_open(CommentId(3))));
    }

    #[gpui::test]
    fn a_failed_reply_keeps_its_field_open_with_the_text(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = thread_three(&workspace, cx);
        let root = CommentId(3);
        workspace.update(cx, |workspace, _| {
            workspace.source = crate::workspace::DataSource::Connecting;
        });

        click("comment-reply-open-3", cx);
        cx.simulate_input("Thanks");
        cx.simulate_keystrokes("cmd-enter");
        cx.run_until_parked();
        redraw(cx);

        assert!(review.read_with(cx, |review, _| review.reply_is_open(root)));
        assert_eq!(
            review
                .update(cx, |review, cx| review.reply_input_for_test(root, cx))
                .read_with(cx, |input, _| input.text()),
            "Thanks"
        );
        assert!(!review.read_with(cx, |review, _| review.reply_sending(root)));
    }

    #[gpui::test]
    fn resolve_folds_a_sent_thread_and_reopen_brings_it_back(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        thread_three(&workspace, cx);
        let id = CommentId(3);
        let resolve_there = cx.debug_bounds("comment-resolve-3").is_some();

        click("comment-resolve-3", cx);
        let resolved = comment_state(&workspace, id, cx);
        let folded = cx.debug_bounds("comment-folded-3").is_some();
        click("comment-folded-3", cx);
        click("comment-resolve-3", cx);

        assert!(resolve_there);
        assert_eq!(resolved, swarm_protocol::CommentState::Resolved);
        assert!(folded, "a resolved thread folds");
        assert_eq!(
            comment_state(&workspace, id, cx),
            swarm_protocol::CommentState::Sent,
            "Reopen sets the thread back to sent"
        );
    }

    #[gpui::test]
    fn only_a_pending_thread_offers_delete(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        thread_three(&workspace, cx);
        let sent = (
            cx.debug_bounds("comment-delete-3").is_some(),
            cx.debug_bounds("comment-resolve-3").is_some(),
        );

        change_comment(
            &workspace,
            CommentId(3),
            |comment| {
                comment.state = swarm_protocol::CommentState::Pending;
                comment.sent_at = None;
                comment.delivered_at = None;
            },
            cx,
        );
        let pending = (
            cx.debug_bounds("comment-delete-3").is_some(),
            cx.debug_bounds("comment-resolve-3").is_some(),
        );

        assert_eq!(sent, (false, true));
        assert_eq!(pending, (true, false));
    }

    #[gpui::test]
    fn a_delivery_event_changes_the_thread_from_in_flight_to_delivered(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = thread_three(&workspace, cx);
        let tag = |cx: &VisualTestContext| {
            review.read_with(cx, |review, _| review.state_text_for_test(CommentId(3)))
        };

        change_comment(&workspace, CommentId(3), |c| c.delivered_at = None, cx);
        let in_flight = tag(cx);
        change_comment(
            &workspace,
            CommentId(3),
            |c| c.delivered_at = c.sent_at.map(|at| at + 12_000),
            cx,
        );
        let delivered = tag(cx);

        assert_eq!(in_flight.as_deref(), Some("In flight"));
        assert!(
            delivered.is_some_and(|text| text.starts_with("Delivered ") && text.ends_with(" ago")),
        );
    }

    /// The accessibility name and state of an element.
    fn a11y_of(element: impl IntoElement) -> (Option<String>, Option<bool>) {
        use gpui::Element as _;

        let element = element.into_element();
        let mut node = gpui::accesskit::Node::new(Role::Unknown);

        element.write_a11y_info(&mut node);

        (node.label().map(str::to_owned), node.is_selected())
    }

    #[gpui::test]
    fn the_reply_button_does_not_claim_to_be_a_toggle(cx: &mut TestAppContext) {
        use gpui::{Element as _, RenderOnce as _};

        let (workspace, cx) = setup(cx);
        let review = thread_three(&workspace, cx);
        let root = CommentId(3);
        let handle = review.update(cx, |review, cx| review.reply_button_focus(root, cx));
        click("comment-reply-open-3", cx);
        assert!(review.read_with(cx, |review, _| review.reply_is_open(root)));

        let (label, toggled) = cx.update(|window, cx| {
            let button = comments::reply_open_button(root, &handle, &review);
            let element = button.render(window, cx).into_element();
            let mut node = gpui::accesskit::Node::new(Role::Unknown);

            element.write_a11y_info(&mut node);

            (node.label().map(str::to_owned), node.toggled())
        });

        assert_eq!(label.as_deref(), Some("Reply"));
        assert_eq!(toggled, None);
    }

    #[gpui::test]
    fn the_cursor_line_is_selected_and_named_for_a_screen_reader(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        let colors = cx.update(|_, cx| cx.theme().colors().clone());
        let line = DiffLine {
            kind: DiffLineKind::Added,
            text: "let cell = grid.cell(row, column);".into(),
        };
        let row = |cursor: Option<DiffSide>| {
            let ctx = LineCtx {
                view: review.clone(),
                file: 0,
                hunk: 0,
                line: 0,
                cursor,
                code: None,
            };

            unified_row(0, Some(&line), (0, 85), &colors, &ctx).map(a11y_of)
        };

        let on = row(Some(DiffSide::New));
        let off = row(None);

        assert_eq!(
            on,
            Some((
                Some("Line 85, added, let cell = grid.cell(row, column);".to_owned()),
                Some(true)
            ))
        );
        assert_eq!(
            off,
            Some((
                Some("Line 85, added, let cell = grid.cell(row, column);".to_owned()),
                Some(false)
            ))
        );
    }

    #[gpui::test]
    fn the_cursor_half_of_a_split_row_is_the_selected_one(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        review.update(cx, |review, cx| review.set_style(DiffStyle::Split, cx));
        redraw(cx);
        let colors = cx.update(|_, cx| cx.theme().colors().clone());
        let diff = workspace.read_with(cx, |workspace, _| {
            workspace
                .data
                .task_diff(TaskId(0), ReviewSource::Live)
                .cloned()
        });
        let diff = diff.expect("the sample has a Live diff");
        let (hunk_index, hunk) = diff.files[0]
            .hunks
            .iter()
            .enumerate()
            .find(|(_, hunk)| {
                hunk.lines
                    .iter()
                    .any(|line| line.kind == DiffLineKind::Context)
            })
            .expect("a hunk with a context line");
        let at = hunk
            .lines
            .iter()
            .position(|line| line.kind == DiffLineKind::Context)
            .unwrap_or(0);
        let numbers = crate::review_model::hunk_numbers(hunk)[at];
        let side = |number: u32| Side {
            line: u32::try_from(at).unwrap_or(0),
            number,
        };
        let hunk_at = u32::try_from(hunk_index).unwrap_or(0);
        let ctx = |cursor: Option<DiffSide>| LineCtx {
            view: review.clone(),
            file: 0,
            hunk: hunk_at,
            line: u32::try_from(at).unwrap_or(0),
            cursor,
            code: None,
        };
        let read = |cursor: Option<DiffSide>| {
            let (left, right) = (ctx(cursor), ctx(cursor));

            a11y_of(split_line(
                0,
                &diff,
                (0, hunk_at),
                (
                    (Some(side(numbers.0)), &left),
                    (Some(side(numbers.1)), &right),
                ),
                &colors,
            ))
        };

        let (new_label, new_selected) = read(Some(DiffSide::New));
        let (old_label, old_selected) = read(Some(DiffSide::Old));
        let (none_label, none_selected) = read(None);

        assert_eq!(new_selected, Some(true));
        assert_eq!(old_selected, Some(true));
        assert_eq!(none_selected, Some(false));
        assert!(
            new_label
                .is_some_and(|label| label.starts_with(&format!("Line {}, unchanged", numbers.1)))
        );
        assert!(
            old_label
                .is_some_and(|label| label.starts_with(&format!("Line {}, unchanged", numbers.0)))
        );
        assert!(
            none_label
                .as_deref()
                .is_some_and(|label| label.starts_with("Old line") && label.contains("unchanged"))
        );
    }

    /// What an element puts in the accessibility tree.
    #[derive(Debug, PartialEq)]
    struct Spoken {
        role: Option<Role>,
        label: Option<String>,
        value: Option<String>,
        live: Option<Live>,
    }

    fn spoken(element: impl IntoElement) -> Spoken {
        use gpui::Element as _;

        let element = element.into_element();
        let mut node = gpui::accesskit::Node::new(Role::Unknown);

        element.write_a11y_info(&mut node);

        Spoken {
            role: element.a11y_role(),
            label: node.label().map(str::to_owned),
            value: node.value().map(str::to_owned),
            live: node.live(),
        }
    }

    fn render_once(region: impl RenderOnce, cx: &mut VisualTestContext) -> Spoken {
        cx.update(|window, cx| spoken(region.render(window, cx)))
    }

    #[gpui::test]
    fn an_error_is_spoken_at_once(cx: &mut TestAppContext) {
        let (_workspace, cx) = setup(cx);

        let alert = render_once(error_alert("review-approve-error", "Not connected"), cx);

        assert_eq!(alert.role, Some(Role::Alert));
        assert_eq!(alert.value.as_deref(), Some("Not connected"));
        assert_eq!(alert.live, Some(Live::Assertive));
    }

    #[gpui::test]
    fn the_agent_status_in_the_header_is_text_that_is_not_live(cx: &mut TestAppContext) {
        let (_workspace, cx) = setup(cx);

        let working = cx.update(|_, _| spoken(header_pill(2)));

        assert_eq!(working.role, Some(Role::Label));
        assert_eq!(working.value.as_deref(), Some("2 agents working"));
        assert_eq!(working.live, None);
    }

    #[gpui::test]
    fn only_the_move_to_none_working_is_spoken(cx: &mut TestAppContext) {
        let (_workspace, cx) = setup(cx);

        let working = render_once(agents_done_region(2), cx);
        let done = render_once(agents_done_region(0), cx);

        assert_eq!(done.value.as_deref(), Some("All agents done"));
        assert_eq!(done.live, Some(Live::Polite));
        assert!(working.value.as_deref().is_none_or(str::is_empty));
        assert_eq!(working.live, Some(Live::Polite));
    }

    #[gpui::test]
    fn the_header_draws_the_region_that_speaks_the_move_to_done(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let _review = open_review(&workspace, cx);

        assert!(cx.debug_bounds("review-agents-done").is_some());
    }

    #[gpui::test]
    fn the_header_place_and_totals_are_text_in_the_tree(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        let input = review.read_with(cx, |review, _| review.input.clone());
        let input = input.expect("the sample has a diff");
        let stat = input.diff.as_ref().map(|diff| diff.stat);

        let (place, counts) = ReviewView::summary(&input);
        let (place, counts) = (spoken(place), counts.map(spoken));

        assert_eq!(place.role, Some(Role::Label));
        assert!(
            place
                .value
                .is_some_and(|value| !value.is_empty() && !value.ends_with('\u{b7}'))
        );
        assert_eq!(
            counts.map(|counts| counts.value),
            stat.map(|stat| Some(format!(
                "{}, {}",
                plural(stat.additions, "addition", "additions"),
                plural(stat.deletions, "deletion", "deletions")
            )))
        );
    }

    #[gpui::test]
    fn note_rows_and_hunk_headers_put_their_text_in_the_tree(cx: &mut TestAppContext) {
        let (_workspace, cx) = setup(cx);

        let note = see_label_in(note_label(3, Note::Truncated(1_200)), cx);
        let hunk = cx.update(|_, _| spoken(hunk_text(4, "@@ -1,3 +1,4 @@ fn main".to_owned())));

        assert_eq!(note.role, Some(Role::Label));
        assert_eq!(note.value.as_deref(), Some("1,200 lines not shown"));
        assert_eq!(hunk.role, Some(Role::Label));
        assert_eq!(hunk.value.as_deref(), Some("@@ -1,3 +1,4 @@ fn main"));
    }

    #[gpui::test]
    fn the_diff_body_is_a_list_named_diff(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        let colors = cx.update(|_, cx| cx.theme().colors().clone());

        let body = review.update(cx, |review, cx| spoken(review.diff_body(&colors, cx)));

        assert_eq!(body.role, Some(Role::List));
        assert_eq!(body.label.as_deref(), Some("Diff"));
    }

    #[gpui::test]
    fn a_reply_says_when_it_is_on_its_way_and_when_it_went_through(cx: &mut TestAppContext) {
        let (_workspace, cx) = setup(cx);

        let sending = comments::reply_status(3, true, false).map(|region| render_once(region, cx));
        let sent = comments::reply_status(3, false, true).map(|region| render_once(region, cx));

        assert_eq!(
            sending.map(|node| (node.role, node.value, node.live)),
            Some((
                Some(Role::Status),
                Some("Sending reply".to_owned()),
                Some(Live::Polite)
            ))
        );
        assert_eq!(
            sent.and_then(|node| node.value).as_deref(),
            Some("Reply sent")
        );
        assert!(comments::reply_status(3, false, false).is_none());
    }

    #[gpui::test]
    fn a_reply_that_went_through_is_marked_sent_until_the_field_opens_again(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = setup(cx);
        let review = thread_three(&workspace, cx);
        let root = CommentId(3);

        click("comment-reply-open-3", cx);
        cx.simulate_input("Thanks");
        cx.simulate_keystrokes("cmd-enter");
        cx.run_until_parked();
        redraw(cx);
        let sent = review.read_with(cx, |review, _| review.reply_sent(root));
        click("comment-reply-open-3", cx);
        let reopened = review.read_with(cx, |review, _| review.reply_sent(root));

        assert!(sent);
        assert!(!reopened);
    }

    #[gpui::test]
    fn home_and_end_move_the_changes_panel_cursor_to_the_first_and_last_row(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = setup(cx);
        redraw(cx);
        let list = workspace.read_with(cx, |workspace, _| workspace.changes_list.clone());
        let handle = list.read_with(cx, |list, _| list.tree_focus().clone());
        let rows = list.read_with(cx, |list, _| list.tree_rows().len());
        cx.update(|window, cx| window.focus(&handle, cx));
        redraw(cx);
        list.update(cx, |list, cx| list.put_cursor_for_test(2, cx));

        cx.simulate_keystrokes("end");
        let at_end = list.read_with(cx, |list, _| list.cursor_at());
        cx.simulate_keystrokes("home");
        let at_start = list.read_with(cx, |list, _| list.cursor_at());

        assert_eq!(at_end, Some(rows - 1));
        assert_eq!(at_start, Some(0));
    }

    fn review_walk(key: &str, cx: &mut TestAppContext) -> Vec<String> {
        use gpui::Focusable as _;

        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        let root = workspace.read_with(cx, Workspace::focus_handle);
        let tree = review.read_with(cx, |review, _| review.tree_focus().clone());
        cx.update(|window, cx| window.focus(&tree, cx));
        redraw(cx);

        swarm_ui::test_support::tab_walk(cx, &root, key)
    }

    #[gpui::test]
    fn tab_visits_the_review_stops_in_order_and_names_each(cx: &mut TestAppContext) {
        let stops = review_walk("tab", cx);

        assert_eq!(
            stops[..8],
            [
                "Tree File tree",
                "RadioButton Live",
                "RadioButton Unified",
                "List Diff",
                "Button Collapse, lib.rs",
                "CheckBox Viewed, lib.rs",
                "Button Collapse, theme.rs",
                "CheckBox Viewed, theme.rs",
            ]
        );
        assert!(
            stops
                .iter()
                .all(|stop| !matches!(stop.as_str(), "unnamed" | "nothing" | "not drawn")),
            "{stops:?}"
        );
    }

    #[gpui::test]
    fn shift_tab_visits_the_review_stops_in_reverse(cx: &mut TestAppContext) {
        let forward = review_walk("tab", cx);
        let backward = review_walk("shift-tab", cx);

        let mut expected = vec![forward[0].clone()];
        expected.extend(forward[1..].iter().rev().cloned());
        assert_eq!(backward, expected);
    }

    fn change_merged(
        workspace: &Entity<Workspace>,
        change: impl FnOnce(&mut TaskDiff),
        cx: &mut VisualTestContext,
    ) {
        workspace.update(cx, |workspace, cx| {
            let key = (swarm_protocol::TaskId(0), ReviewSource::Merged);
            if let Some(diff) = workspace.data.diffs.get_mut(&key) {
                let mut changed = (**diff).clone();
                changed.fingerprint += 1;
                change(&mut changed);
                *diff = Rc::new(changed);
            }
            cx.notify();
        });
        redraw(cx);
    }

    /// How many shown files are viewed and how many are folded.
    fn marked(review: &Entity<ReviewView>, cx: &VisualTestContext) -> (usize, usize, usize) {
        review.read_with(cx, |review, _| {
            let shown = review.shown_files();

            (
                shown.len(),
                shown.iter().filter(|f| review.is_file_viewed(**f)).count(),
                shown.iter().filter(|f| review.is_collapsed(**f)).count(),
            )
        })
    }

    fn approve_merged(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) {
        workspace.update(cx, |workspace, _| workspace.data.comments.clear());
        use_source(workspace, ReviewSource::Merged, cx);
        click("review-approve", cx);
    }

    #[gpui::test]
    fn approving_marks_every_file_viewed_and_folds_it(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        let before = marked(&review, cx);

        approve_merged(&workspace, cx);
        let (files, viewed, folded) = marked(&review, cx);

        assert_eq!(before.1, 0);
        assert!(files > 1);
        assert_eq!((viewed, folded), (files, files));
    }

    #[gpui::test]
    fn after_new_work_changed_files_open_up_new_files_are_open_and_the_rest_stays_folded(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        approve_merged(&workspace, cx);
        let files = marked(&review, cx).0;

        change_merged(
            &workspace,
            |diff| {
                diff.files[0].digest += 1;
                let mut added = diff.files[1].clone();
                added.path = PathBuf::from("new.rs");
                added.digest += 100;
                diff.files.push(added);
            },
            cx,
        );
        let (total, viewed, folded) = marked(&review, cx);
        let (changed, untouched, new) = review.read_with(cx, |review, _| {
            (
                (review.is_file_viewed(0), review.is_collapsed(0)),
                (review.is_file_viewed(1), review.is_collapsed(1)),
                (review.is_file_viewed(files), review.is_collapsed(files)),
            )
        });

        assert_eq!(total, files + 1);
        assert_eq!(
            changed,
            (false, false),
            "a changed file is unviewed and open"
        );
        assert_eq!(
            untouched,
            (true, true),
            "an unchanged file stays viewed and folded"
        );
        assert_eq!(new, (false, false), "a new file is open");
        assert_eq!((viewed, folded), (files - 1, files - 1));
    }

    #[gpui::test]
    fn a_fold_the_user_made_follows_the_digest_of_the_file(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);

        let has_lines = |review: &Entity<ReviewView>, cx: &VisualTestContext| {
            review.read_with(cx, |review, _| {
                review
                    .rows()
                    .iter()
                    .any(|row| matches!(row, Row::Line { file: 0, .. }))
            })
        };

        review.update(cx, |review, cx| review.toggle_collapsed(0, cx));
        let folded = (
            review.read_with(cx, |review, _| review.is_collapsed(0)),
            has_lines(&review, cx),
        );
        change_first_file(&workspace, cx);
        let after = (
            review.read_with(cx, |review, _| review.is_collapsed(0)),
            has_lines(&review, cx),
        );

        assert_eq!(folded, (true, false));
        assert_eq!(after, (false, true), "a file that changed is open again");
    }

    #[gpui::test]
    fn marks_the_daemon_stored_count_only_for_files_that_still_have_their_digest(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        let (worktree, path, digest) = workspace.read_with(cx, |workspace, _| {
            let diff = &workspace.data.diffs[&(swarm_protocol::TaskId(0), ReviewSource::Live)];

            (
                diff.files[0].worktree.clone(),
                diff.files[0].path.clone(),
                diff.files[0].digest,
            )
        });
        let stored = |digest| ReviewMark {
            worktree: worktree.clone(),
            path: path.clone(),
            viewed: Some(digest),
            folded: Some(digest),
        };

        review.update(cx, |review, cx| {
            review.load_marks(TaskId(0), vec![stored(digest + 1)], cx);
        });
        let stale = review.read_with(cx, |review, _| {
            (review.is_file_viewed(0), review.is_collapsed(0))
        });
        review.update(cx, |review, cx| {
            review.load_marks(TaskId(0), vec![stored(digest)], cx);
        });
        let current = review.read_with(cx, |review, _| {
            (review.is_file_viewed(0), review.is_collapsed(0))
        });

        assert_eq!(stale, (false, false));
        assert_eq!(current, (false, false), "a mark made earlier wins");
    }

    #[gpui::test]
    fn marks_the_daemon_stored_come_back_as_viewed_and_folded(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        let (worktree, path, digest) = workspace.read_with(cx, |workspace, _| {
            let diff = &workspace.data.diffs[&(swarm_protocol::TaskId(0), ReviewSource::Live)];

            (
                diff.files[0].worktree.clone(),
                diff.files[0].path.clone(),
                diff.files[0].digest,
            )
        });

        review.update(cx, |review, cx| {
            review.load_marks(
                TaskId(0),
                vec![ReviewMark {
                    worktree,
                    path,
                    viewed: Some(digest),
                    folded: Some(digest),
                }],
                cx,
            );
        });

        let state = review.read_with(cx, |review, _| {
            (review.is_file_viewed(0), review.is_collapsed(0))
        });
        assert_eq!(state, (true, true));
    }

    #[gpui::test]
    fn the_marks_of_a_task_list_every_viewed_and_folded_file(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);

        review.update(cx, |review, cx| {
            review.toggle_viewed(0, cx);
            review.toggle_collapsed(1, cx);
        });

        let marks = review.read_with(cx, |review, _| review.marks_of(TaskId(0)));
        assert_eq!(marks.len(), 2);
        assert!(
            marks
                .iter()
                .any(|mark| mark.viewed.is_some() && mark.folded.is_some())
        );
        assert!(
            marks
                .iter()
                .any(|mark| mark.viewed.is_none() && mark.folded.is_some())
        );
    }

    /// A real task whose Merged diff holds one file, with Review open on it, against a
    /// daemon that records the marks it is sent and answers `stored` when asked.
    fn marks_workspace(
        stored: Vec<ReviewMark>,
        cx: &mut TestAppContext,
    ) -> (
        Entity<Workspace>,
        Entity<ReviewView>,
        &mut VisualTestContext,
        flume::Receiver<Vec<ReviewMark>>,
    ) {
        marks_workspace_failing(stored, 0, cx)
    }

    /// As [`marks_workspace`], with the first `failing_reads` reads of the stored marks
    /// answered with an error.
    fn marks_workspace_failing(
        stored: Vec<ReviewMark>,
        failing_reads: usize,
        cx: &mut TestAppContext,
    ) -> (
        Entity<Workspace>,
        Entity<ReviewView>,
        &mut VisualTestContext,
        flume::Receiver<Vec<ReviewMark>>,
    ) {
        use crate::daemon::tests::{fake_daemon_replying, real_task_workspace};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use swarm_protocol::{Event, Request};

        let (sent, saved) = flume::unbounded();
        let reads = AtomicUsize::new(0);
        let socket = fake_daemon_replying(move |request| match request {
            Request::ReviewMarks { call, .. }
                if reads.fetch_add(1, Ordering::SeqCst) < failing_reads =>
            {
                Some(Event::Error {
                    call: Some(call),
                    id: None,
                    message: "no marks".to_owned(),
                })
            }
            Request::ReviewMarks { call, .. } => Some(Event::ReviewMarks {
                call,
                marks: stored.clone(),
            }),
            Request::SetReviewMarks { call, marks, .. } => {
                sent.send(marks).ok();

                Some(Event::Done { call })
            }
            Request::ApproveTask { call, .. } => Some(Event::Done { call }),
            _ => None,
        });
        let (workspace, cx, _client) = real_task_workspace(&socket, cx);
        cx.update(|window, _| window.activate_window());

        workspace.update(cx, |workspace, cx| {
            let mut diff = crate::daemon::tests::diff_of(7, ReviewSource::Merged, 5);
            diff.files = vec![
                FileDiff {
                    digest: 11,
                    ..file_diff(FileChange::Modified)
                },
                FileDiff {
                    path: PathBuf::from("src/b.rs"),
                    digest: 22,
                    ..file_diff(FileChange::Modified)
                },
            ];
            workspace.data.store_diff(diff);
            workspace.data.comments.clear();
            workspace
                .review_sources
                .insert(TaskId(0), ReviewSource::Merged);
            workspace.set_view(View::Review, cx);
        });
        redraw(cx);
        let review = workspace.read_with(cx, |workspace, _| workspace.review.clone());

        (workspace, review, cx, saved)
    }

    fn next_saved(
        saved: &flume::Receiver<Vec<ReviewMark>>,
        cx: &mut VisualTestContext,
    ) -> Option<Vec<ReviewMark>> {
        let found = std::cell::RefCell::new(None);

        crate::daemon::tests::wait_until(cx, |cx| {
            redraw(cx);
            *found.borrow_mut() = saved.try_recv().ok();

            found.borrow().is_some()
        });

        found.into_inner()
    }

    #[gpui::test]
    fn viewing_a_file_sends_the_marks_to_the_daemon(cx: &mut TestAppContext) {
        let (_workspace, review, cx, saved) = marks_workspace(Vec::new(), cx);

        review.update(cx, |review, cx| review.toggle_viewed(1, cx));

        let marks = next_saved(&saved, cx).expect("the marks were sent");
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].path, PathBuf::from("src/b.rs"));
        assert_eq!((marks[0].viewed, marks[0].folded), (Some(22), Some(22)));
    }

    #[gpui::test]
    fn approving_sends_every_file_as_viewed_and_folded(cx: &mut TestAppContext) {
        let (_workspace, review, cx, saved) = marks_workspace(Vec::new(), cx);

        click("review-approve", cx);

        let marks = next_saved(&saved, cx).expect("the marks were sent");
        let state = review.read_with(cx, |review, _| {
            (review.is_file_viewed(0), review.is_collapsed(0))
        });
        assert_eq!(marks.len(), 2);
        assert!(
            marks
                .iter()
                .all(|mark| mark.viewed.is_some() && mark.folded.is_some())
        );
        assert_eq!(state, (true, true));
    }

    #[gpui::test]
    fn the_marks_the_daemon_stored_are_read_when_review_opens(cx: &mut TestAppContext) {
        let stored = vec![ReviewMark {
            worktree: PathBuf::from("/w"),
            path: PathBuf::from("src/a.rs"),
            viewed: Some(11),
            folded: Some(11),
        }];
        let (_workspace, review, cx, _saved) = marks_workspace(stored, cx);

        let loaded = crate::daemon::tests::wait_until(cx, |cx| {
            redraw(cx);
            review.read_with(cx, |review, _| review.is_file_viewed(0))
        });

        let (second, folded) = review.read_with(cx, |review, _| {
            (review.is_file_viewed(1), review.is_collapsed(0))
        });
        assert!(loaded);
        assert!(folded);
        assert!(!second, "only the stored file is viewed");
    }

    fn stored_first_file() -> Vec<ReviewMark> {
        vec![ReviewMark {
            worktree: PathBuf::from("/w"),
            path: PathBuf::from("src/a.rs"),
            viewed: Some(11),
            folded: Some(11),
        }]
    }

    #[gpui::test]
    fn a_failed_read_of_the_stored_marks_never_lets_a_save_replace_them(cx: &mut TestAppContext) {
        let (_workspace, review, cx, saved) =
            marks_workspace_failing(stored_first_file(), usize::MAX, cx);
        crate::daemon::tests::wait_a_little();
        redraw(cx);

        review.update(cx, |review, cx| review.toggle_viewed(1, cx));
        let sent = next_saved(&saved, cx);

        assert_eq!(sent, None);
    }

    #[gpui::test]
    fn marks_made_while_disconnected_are_saved_after_the_next_load(cx: &mut TestAppContext) {
        let (workspace, review, cx, saved) = marks_workspace(stored_first_file(), cx);
        crate::daemon::tests::wait_until(cx, |cx| {
            redraw(cx);
            review.read_with(cx, |review, _| review.is_file_viewed(0))
        });
        let client = workspace.read_with(cx, |workspace, _| workspace.daemon.clone());

        workspace.update(cx, |workspace, _| workspace.daemon = None);
        review.update(cx, |review, cx| review.toggle_viewed(1, cx));
        let while_disconnected = saved.try_recv().ok();
        workspace.update(cx, |workspace, cx| {
            workspace.daemon = client;
            cx.notify();
        });

        let after = next_saved(&saved, cx).expect("the marks were sent after the reload");
        assert_eq!(while_disconnected, None);
        assert_eq!(after.len(), 2, "{after:?}");
    }

    /// Scrolls the body so that this row is the first one in view.
    fn scroll_body_to(review: &Entity<ReviewView>, row: usize, cx: &mut VisualTestContext) {
        review.update(cx, |review, cx| {
            review.body_list.scroll_to(ListOffset {
                item_ix: row,
                offset_in_item: px(0.),
            });
            cx.notify();
        });
        redraw(cx);
    }

    #[gpui::test]
    fn the_header_of_the_file_in_view_sticks_to_the_top_until_the_next_header_pushes_it_out(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        let (inside, last) = review.read_with(cx, |review, _| {
            let range = review.body.range_of(0).expect("the first file has rows");

            (range.start + 2, range.end - 1)
        });

        let at_start = review.read_with(cx, |review, _| review.sticky_header());
        scroll_body_to(&review, inside, cx);
        let sticking = review.read_with(cx, |review, _| review.sticky_header());
        let shown = cx.debug_bounds("review-sticky-header").is_some();
        scroll_body_to(&review, last, cx);
        let pushed = review.read_with(cx, |review, _| review.sticky_header());

        assert_eq!(at_start, None, "the first header is in view");
        assert_eq!(sticking, Some((0, px(0.))));
        assert!(shown);
        assert!(
            pushed.is_some_and(|(file, push)| file == 0 && push < px(0.)),
            "{pushed:?}"
        );
    }

    #[gpui::test]
    fn a_header_row_that_is_partly_scrolled_off_already_sticks(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        let header = review.read_with(cx, |review, _| {
            review
                .body
                .range_of(0)
                .expect("the first file has rows")
                .start
        });

        review.update(cx, |review, cx| {
            review.body_list.scroll_to(ListOffset {
                item_ix: header,
                offset_in_item: px(4.),
            });
            cx.notify();
        });
        redraw(cx);
        let sticking = review.read_with(cx, |review, _| review.sticky_header());

        assert_eq!(sticking, Some((0, px(0.))));
    }

    #[gpui::test]
    fn the_controls_of_a_sticky_header_keep_working(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = open_review(&workspace, cx);
        let inside = review.read_with(cx, |review, _| {
            review
                .body
                .range_of(0)
                .expect("the first file has rows")
                .start
                + 2
        });
        scroll_body_to(&review, inside, cx);

        click("review-viewed-0", cx);

        let viewed = review.read_with(cx, |review, _| review.is_file_viewed(0));
        assert!(viewed);
    }

    #[test]
    fn the_pill_counts_agents() {
        assert_eq!(pill_label(0), "All agents done");
        assert_eq!(pill_label(1), "1 agent working");
        assert_eq!(pill_label(2), "2 agents working");
    }

    #[test]
    fn a_long_error_is_cut_short() {
        assert_eq!(short("one\ntwo"), "one");
        assert!(short(&"x".repeat(200)).chars().count() <= 81);
    }

    /// The workspace, its window, the count of story reads, and the story marks the daemon got.
    type StoryHarness<'a> = (
        Entity<Workspace>,
        &'a mut VisualTestContext,
        Arc<std::sync::atomic::AtomicUsize>,
        flume::Receiver<(String, bool)>,
    );

    /// A Review of the Merged or Live diff of a real task, with a daemon that counts the
    /// story reads and answers each with `story(read number)`.
    fn story_workspace(
        source: ReviewSource,
        story: impl Fn(usize) -> StoryView + Send + 'static,
        cx: &mut TestAppContext,
    ) -> StoryHarness<'_> {
        story_workspace_replying(source, move |read| Some(story(read)), cx)
    }

    /// Like `story_workspace`; a read that gets `None` fails.
    fn story_workspace_replying(
        source: ReviewSource,
        story: impl Fn(usize) -> Option<StoryView> + Send + 'static,
        cx: &mut TestAppContext,
    ) -> StoryHarness<'_> {
        story_workspace_answering(source, move |read| story(read).map(Some), cx)
    }

    /// Like `story_workspace_replying`; a read can also answer that the task has no story.
    fn story_workspace_answering(
        source: ReviewSource,
        story: impl Fn(usize) -> Option<Option<StoryView>> + Send + 'static,
        cx: &mut TestAppContext,
    ) -> StoryHarness<'_> {
        use crate::daemon::tests::{fake_daemon_replying, real_task_workspace};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use swarm_protocol::{Event, Request};

        let reads = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&reads);
        let (sent, marked) = flume::unbounded();
        let socket = fake_daemon_replying(move |request| match request {
            Request::TaskStory { call, .. } => {
                Some(story(counted.fetch_add(1, Ordering::SeqCst)).map_or_else(
                    || Event::Error {
                        call: Some(call),
                        id: None,
                        message: "no story".to_owned(),
                    },
                    |story| Event::TaskStory { call, story },
                ))
            }
            Request::SetStoryMark {
                call,
                step,
                reviewed,
                ..
            } => {
                sent.send((step, reviewed)).ok();

                Some(Event::Done { call })
            }
            Request::SetFindingDismissed {
                call,
                finding,
                dismissed,
                ..
            } => {
                sent.send((finding, dismissed)).ok();

                Some(Event::Done { call })
            }
            Request::RefreshStory { call, .. } => {
                sent.send(("refresh".to_owned(), true)).ok();

                Some(Event::Done { call })
            }
            _ => None,
        });
        let (workspace, cx, _client) = real_task_workspace(&socket, cx);
        cx.update(|window, _| window.activate_window());

        workspace.update(cx, |workspace, cx| {
            workspace
                .data
                .store_diff(crate::daemon::tests::diff_of(7, source, 5));
            workspace.data.comments.clear();
            workspace.review_sources.insert(TaskId(0), source);
            workspace.set_view(View::Review, cx);
        });
        redraw(cx);

        (workspace, cx, reads, marked)
    }

    fn story_marks(workspace: &Entity<Workspace>, cx: &VisualTestContext) -> Option<usize> {
        workspace.read_with(cx, |workspace, _| {
            let data = &workspace.data;

            data.story(TaskId(0))
                .map(|_| data.story_marks(TaskId(0)).len())
        })
    }

    fn unmarked(read: usize) -> StoryView {
        let mut story = crate::review_model::sample_story(swarm_protocol::TaskId(7));
        story.marks.clear();
        if read > 0 {
            story.marks.push(StoryMark {
                step: "paint-element".to_owned(),
                digest: 1,
            });
        }

        story
    }

    #[gpui::test]
    fn the_story_loads_when_review_opens_a_task_on_merged(cx: &mut TestAppContext) {
        let (workspace, cx, _reads, _marked) = story_workspace(ReviewSource::Merged, unmarked, cx);

        let loaded = crate::daemon::tests::wait_until(cx, |cx| {
            redraw(cx);
            story_marks(&workspace, cx).is_some()
        });

        assert!(loaded);
    }

    #[gpui::test]
    fn the_story_does_not_load_on_live(cx: &mut TestAppContext) {
        let (workspace, cx, reads, _marked) = story_workspace(ReviewSource::Live, unmarked, cx);
        crate::daemon::tests::wait_a_little();
        redraw(cx);

        assert_eq!(story_marks(&workspace, cx), None);
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[gpui::test]
    fn a_new_merged_diff_reads_the_story_again_once(cx: &mut TestAppContext) {
        use std::sync::atomic::Ordering;

        let (workspace, cx, reads, _marked) = story_workspace(ReviewSource::Merged, unmarked, cx);
        crate::daemon::tests::wait_until(cx, |cx| {
            redraw(cx);
            story_marks(&workspace, cx).is_some()
        });

        workspace.update(cx, |workspace, cx| {
            let diff = crate::daemon::tests::diff_of(7, ReviewSource::Merged, 6);

            workspace.apply_diff(diff, cx);
        });
        let again = crate::daemon::tests::wait_until(cx, |cx| {
            redraw(cx);
            reads.load(Ordering::SeqCst) == 2
        });
        crate::daemon::tests::wait_a_little();
        redraw(cx);

        assert!(again);
        assert_eq!(reads.load(Ordering::SeqCst), 2);
    }

    #[gpui::test]
    fn a_merged_diff_at_the_head_of_the_story_does_not_read_it_again(cx: &mut TestAppContext) {
        use std::sync::atomic::Ordering;

        let (workspace, cx, reads, _marked) = story_workspace(
            ReviewSource::Merged,
            |_| {
                let mut story = unmarked(0);
                "abc".clone_into(&mut story.head);

                story
            },
            cx,
        );
        crate::daemon::tests::wait_until(cx, |cx| {
            redraw(cx);
            story_marks(&workspace, cx).is_some()
        });

        workspace.update(cx, |workspace, cx| {
            let diff = crate::daemon::tests::diff_of(7, ReviewSource::Merged, 6);

            workspace.apply_diff(diff, cx);
        });
        crate::daemon::tests::wait_a_little();
        redraw(cx);

        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }

    #[gpui::test]
    fn a_new_merged_diff_during_a_read_queues_one_more_read(cx: &mut TestAppContext) {
        use std::sync::atomic::Ordering;

        let (workspace, cx, reads, _marked) = story_workspace(ReviewSource::Merged, unmarked, cx);
        crate::daemon::tests::wait_until(cx, |cx| {
            redraw(cx);
            story_marks(&workspace, cx).is_some()
        });

        workspace.update(cx, |workspace, cx| {
            for fingerprint in [6, 7] {
                let diff = crate::daemon::tests::diff_of(7, ReviewSource::Merged, fingerprint);

                workspace.apply_diff(diff, cx);
            }
        });
        let queued = crate::daemon::tests::wait_until(cx, |cx| {
            redraw(cx);
            reads.load(Ordering::SeqCst) == 3
        });

        assert!(queued);
    }

    #[gpui::test]
    fn a_new_live_diff_does_not_read_the_story_again(cx: &mut TestAppContext) {
        use std::sync::atomic::Ordering;

        let (workspace, cx, reads, _marked) = story_workspace(ReviewSource::Merged, unmarked, cx);
        crate::daemon::tests::wait_until(cx, |cx| {
            redraw(cx);
            story_marks(&workspace, cx).is_some()
        });

        workspace.update(cx, |workspace, cx| {
            let diff = crate::daemon::tests::diff_of(7, ReviewSource::Live, 6);

            workspace.apply_diff(diff, cx);
        });
        crate::daemon::tests::wait_a_little();
        redraw(cx);

        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }

    #[gpui::test]
    fn a_click_on_story_shows_the_story(cx: &mut TestAppContext) {
        let (workspace, cx, _reads, _sent) = story_workspace(
            ReviewSource::Merged,
            |_| crate::review_model::sample_stale_story(swarm_protocol::TaskId(7)),
            cx,
        );
        crate::daemon::tests::wait_until(cx, |cx| {
            redraw(cx);
            story_marks(&workspace, cx).is_some()
        });
        let review = workspace.read_with(cx, |workspace, _| workspace.review.clone());
        assert!(!review.read_with(cx, |review, _| review.story_shows()));

        let bounds = cx.debug_bounds("review-show");
        assert!(bounds.is_some(), "no Show switch");
        if let Some(bounds) = bounds {
            let left = gpui::point(
                bounds.origin.x + bounds.size.width / 4.,
                bounds.origin.y + bounds.size.height / 2.,
            );
            cx.simulate_click(left, Modifiers::none());
        }
        redraw(cx);

        assert!(review.read_with(cx, |review, _| review.story_shows()));
    }

    #[gpui::test]
    fn refresh_story_sends_the_request_to_the_daemon(cx: &mut TestAppContext) {
        let (workspace, cx, _reads, sent) = story_workspace(
            ReviewSource::Merged,
            |_| crate::review_model::sample_stale_story(swarm_protocol::TaskId(7)),
            cx,
        );
        crate::daemon::tests::wait_until(cx, |cx| {
            redraw(cx);
            story_marks(&workspace, cx).is_some()
        });
        let review = workspace.read_with(cx, |workspace, _| workspace.review.clone());
        review.update(cx, |review, cx| review.story_set_mode(Mode::Story, cx));
        redraw(cx);

        click("story-refresh", cx);
        let asked = crate::daemon::tests::wait_until(cx, |cx| {
            redraw(cx);
            !sent.is_empty()
        });

        assert!(asked);
        assert_eq!(sent.try_recv().ok(), Some(("refresh".to_owned(), true)));
    }

    #[gpui::test]
    fn two_refresh_asks_send_one_request(cx: &mut TestAppContext) {
        let (workspace, cx, _reads, sent) = story_workspace(
            ReviewSource::Merged,
            |_| crate::review_model::sample_stale_story(swarm_protocol::TaskId(7)),
            cx,
        );
        crate::daemon::tests::wait_until(cx, |cx| {
            redraw(cx);
            story_marks(&workspace, cx).is_some()
        });

        workspace.update(cx, |workspace, cx| {
            workspace.refresh_story(TaskId(0), cx);
            workspace.refresh_story(TaskId(0), cx);
        });
        crate::daemon::tests::wait_until(cx, |cx| {
            redraw(cx);
            !sent.is_empty()
        });
        crate::daemon::tests::wait_a_little();
        redraw(cx);

        assert_eq!(sent.len(), 1);
    }

    #[gpui::test]
    fn a_pending_refresh_shows_refreshing_without_the_button(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        stale_story_open(&workspace, cx);
        set_agents(&workspace, AgentStatus::Done, cx);

        workspace.update(cx, |workspace, _| {
            workspace.data.story_refreshing.insert(TaskId(0));
        });
        let refresh =
            workspace.read_with(cx, |workspace, _| workspace.data.story_refresh(TaskId(0)));

        assert_eq!(refresh, Refresh::Running);
    }

    /// Makes the first worker of the task a daemon agent with this state.
    fn set_worker(
        workspace: &Entity<Workspace>,
        lifecycle: swarm_protocol::AgentLifecycle,
        status: swarm_protocol::AgentStatus,
        story_writer: bool,
        cx: &mut VisualTestContext,
    ) {
        workspace.update(cx, |workspace, _| {
            let writer = workspace
                .data
                .tasks
                .first()
                .and_then(|task| task.workers.first())
                .copied();
            let agent = workspace
                .data
                .agents
                .iter_mut()
                .find(|agent| Some(agent.id) == writer);

            if let Some(agent) = agent {
                agent.daemon = Some(crate::model::DaemonAgent {
                    id: swarm_protocol::AgentId(1),
                    project: swarm_protocol::ProjectId(1),
                    task: Some(swarm_protocol::TaskId(1)),
                    role: swarm_protocol::AgentRole::Worker,
                    terminal: None,
                    status,
                    message: None,
                    lifecycle,
                    revision: 1,
                    worktree: PathBuf::new(),
                    branch: "swarm/x".into(),
                    story_writer,
                    busy: matches!(
                        (lifecycle, status),
                        (swarm_protocol::AgentLifecycle::Starting, _)
                            | (
                                swarm_protocol::AgentLifecycle::Running,
                                swarm_protocol::AgentStatus::Unknown
                                    | swarm_protocol::AgentStatus::Working
                            )
                    ),
                });
            }
        });
    }

    #[gpui::test]
    fn a_starting_worker_queues_the_refresh(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        stale_story_open(&workspace, cx);
        set_agents(&workspace, AgentStatus::Done, cx);
        set_worker(
            &workspace,
            swarm_protocol::AgentLifecycle::Starting,
            swarm_protocol::AgentStatus::Idle,
            false,
            cx,
        );

        let refresh =
            workspace.read_with(cx, |workspace, _| workspace.data.story_refresh(TaskId(0)));

        assert_eq!(refresh, Refresh::Queued);
    }

    #[gpui::test]
    fn a_running_story_writer_with_unknown_status_makes_the_refresh_running(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = setup(cx);
        stale_story_open(&workspace, cx);
        set_agents(&workspace, AgentStatus::Done, cx);
        set_worker(
            &workspace,
            swarm_protocol::AgentLifecycle::Running,
            swarm_protocol::AgentStatus::Unknown,
            true,
            cx,
        );

        let refresh =
            workspace.read_with(cx, |workspace, _| workspace.data.story_refresh(TaskId(0)));

        assert_eq!(refresh, Refresh::Running);
    }

    /// An element with this selector is on screen.
    fn shown_named(name: String, cx: &mut VisualTestContext) -> bool {
        let name: &'static str = Box::leak(name.into_boxed_str());

        cx.debug_bounds(name).is_some()
    }

    /// The sample workspace with the out-of-date sample story, on Merged in Story mode.
    fn stale_story_open(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Entity<ReviewView> {
        workspace.update(cx, |workspace, _| {
            if let Some(id) = workspace.data.diff_id(TaskId(0)) {
                let story = crate::review_model::sample_stale_story(id);

                workspace.data.store_story(id, Some(story), &[]);
            }
        });
        let review = story_open(workspace, cx);
        review.update(cx, |review, cx| review.story_set_mode(Mode::Story, cx));
        redraw(cx);

        review
    }

    fn set_agents(workspace: &Entity<Workspace>, status: AgentStatus, cx: &mut VisualTestContext) {
        workspace.update(cx, |workspace, cx| {
            for agent in &mut workspace.data.agents {
                agent.status = status;
            }
            cx.notify();
        });
        redraw(cx);
    }

    #[gpui::test]
    fn the_banner_is_hidden_when_the_story_is_current(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        review.update(cx, |review, cx| review.story_set_mode(Mode::Story, cx));
        redraw(cx);

        assert!(cx.debug_bounds("story-stale-banner").is_none());
    }

    #[gpui::test]
    fn the_banner_shows_in_story_mode_and_not_in_files_or_on_live(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = stale_story_open(&workspace, cx);
        let in_story = cx.debug_bounds("story-stale-banner").is_some();

        review.update(cx, |review, cx| review.story_set_mode(Mode::Files, cx));
        redraw(cx);
        let in_files = cx.debug_bounds("story-stale-banner").is_some();

        pick_source(&workspace, ReviewSource::Live, cx);
        let on_live = cx.debug_bounds("story-stale-banner").is_some();

        assert!(in_story);
        assert!(!in_files);
        assert!(!on_live);
    }

    #[gpui::test]
    fn the_banner_is_a_status_with_its_label(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = stale_story_open(&workspace, cx);
        set_agents(&workspace, AgentStatus::Working, cx);

        let node = review.update(cx, |review, cx| review.story_banner_node(cx));

        assert_eq!(
            node,
            Some((
                Some(Role::Status),
                Some(
                    "Story out of date, 2 steps out of date, 2 files not in story, Refresh queued"
                        .to_owned()
                )
            ))
        );
    }

    #[gpui::test]
    fn agents_at_work_queue_the_refresh(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        stale_story_open(&workspace, cx);
        set_agents(&workspace, AgentStatus::Working, cx);

        let refresh =
            workspace.read_with(cx, |workspace, _| workspace.data.story_refresh(TaskId(0)));

        assert_eq!(refresh, Refresh::Queued);
        assert!(cx.debug_bounds("story-refresh").is_none());
    }

    #[gpui::test]
    fn agents_that_are_done_make_the_refresh_ready_with_a_button(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        stale_story_open(&workspace, cx);
        set_agents(&workspace, AgentStatus::Done, cx);

        let refresh =
            workspace.read_with(cx, |workspace, _| workspace.data.story_refresh(TaskId(0)));

        assert_eq!(refresh, Refresh::Ready);
        assert!(cx.debug_bounds("story-refresh").is_some());
    }

    #[gpui::test]
    fn a_working_story_writer_makes_the_refresh_running(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        stale_story_open(&workspace, cx);
        set_agents(&workspace, AgentStatus::Done, cx);

        workspace.update(cx, |workspace, _| {
            let writer = workspace
                .data
                .tasks
                .first()
                .and_then(|task| task.workers.first())
                .copied();
            let agent = workspace
                .data
                .agents
                .iter_mut()
                .find(|agent| Some(agent.id) == writer);

            if let Some(agent) = agent {
                agent.status = AgentStatus::Working;
                agent.daemon = Some(crate::model::DaemonAgent {
                    id: swarm_protocol::AgentId(1),
                    project: swarm_protocol::ProjectId(1),
                    task: Some(swarm_protocol::TaskId(1)),
                    role: swarm_protocol::AgentRole::Worker,
                    terminal: None,
                    status: swarm_protocol::AgentStatus::Working,
                    message: None,
                    lifecycle: swarm_protocol::AgentLifecycle::Running,
                    revision: 1,
                    worktree: PathBuf::new(),
                    branch: "swarm/x".into(),
                    story_writer: true,
                    busy: true,
                });
            }
        });

        let refresh =
            workspace.read_with(cx, |workspace, _| workspace.data.story_refresh(TaskId(0)));

        assert_eq!(refresh, Refresh::Running);
    }

    #[gpui::test]
    fn a_stale_step_has_the_tag_and_the_label(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = stale_story_open(&workspace, cx);
        story_flow(&review, cx);

        let (_, label, _) = review.update(cx, |review, cx| review.story_step_node(1, cx));

        assert!(cx.debug_bounds("story-stale-tag-1").is_some());
        assert!(cx.debug_bounds("story-stale-tag-0").is_none());
        assert!(label.is_some_and(|label| label.ends_with(", out of date")));
    }

    #[gpui::test]
    fn flows_with_a_stale_step_have_a_dot_hidden_from_assistive_technology(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = setup(cx);
        let review = stale_story_open(&workspace, cx);

        let hidden = review.update(cx, |_, cx| ReviewView::story_dot_of_flow_hidden(0, cx));

        assert!(hidden);
        assert!(cx.debug_bounds("story-flow-stale-0").is_some());
        assert!(cx.debug_bounds("story-flow-stale-1").is_some());
        assert!(cx.debug_bounds("story-flow-stale-2").is_none());
    }

    #[gpui::test]
    fn the_not_in_story_row_is_a_labelled_button_that_shows_the_file_in_files(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = setup(cx);
        let review = stale_story_open(&workspace, cx);
        let node = review.update(cx, |review, cx| review.story_stale_row_node(cx));
        let glyphs = file_named(&workspace, ReviewSource::Merged, "glyphs.rs", cx);

        click("story-stale-row", cx);

        assert_eq!(
            node,
            Some((Some(Role::Button), Some("Not in story, 2 files".to_owned())))
        );
        assert_eq!(story_at(&review, cx).map(|at| at.0), Some(Mode::Files));
        assert_eq!(review.read_with(cx, |r, _| r.selected_file()), Some(glyphs));
        assert!(body_at_file(&review, glyphs, cx));
    }

    #[gpui::test]
    fn a_file_left_out_shows_the_tag_on_merged_with_a_story_only(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = stale_story_open(&workspace, cx);
        let glyphs = file_named(&workspace, ReviewSource::Merged, "glyphs.rs", cx);
        let other = file_named(&workspace, ReviewSource::Merged, "grid.rs", cx);
        review.update(cx, |review, cx| review.story_set_mode(Mode::Files, cx));
        redraw(cx);
        review.update(cx, |review, cx| review.select_file(glyphs, cx));
        redraw(cx);
        let tag = shown_named(format!("review-not-in-story-{glyphs}"), cx);
        let elsewhere = shown_named(format!("review-not-in-story-{other}"), cx);

        pick_source(&workspace, ReviewSource::Live, cx);
        let on_live = (0..12).any(|file| shown_named(format!("review-not-in-story-{file}"), cx));

        assert!(tag);
        assert!(!elsewhere);
        assert!(!on_live);
    }

    #[gpui::test]
    fn a_story_changed_event_reads_the_story_again(cx: &mut TestAppContext) {
        let (workspace, cx, _reads, _marked) = story_workspace(ReviewSource::Merged, unmarked, cx);
        crate::daemon::tests::wait_until(cx, |cx| {
            redraw(cx);
            story_marks(&workspace, cx) == Some(0)
        });

        workspace.update(cx, |workspace, cx| {
            workspace.story_changed(swarm_protocol::TaskId(7), cx);
        });
        let reloaded = crate::daemon::tests::wait_until(cx, |cx| {
            redraw(cx);
            story_marks(&workspace, cx) == Some(1)
        });

        assert!(reloaded);
    }

    #[gpui::test]
    fn a_story_changed_event_lists_the_comments_again(cx: &mut TestAppContext) {
        let (workspace, cx, _reads, _marked) = story_workspace(ReviewSource::Merged, unmarked, cx);
        workspace.update(cx, |workspace, _| {
            workspace.comments_listed =
                Some((swarm_protocol::TaskId(7), ReviewSource::Merged, None));
        });

        workspace.update(cx, |workspace, cx| {
            workspace.story_changed(swarm_protocol::TaskId(7), cx);
        });

        assert!(workspace.read_with(cx, |workspace, _| workspace.comments_listed.is_none()));
    }

    #[gpui::test]
    fn story_marking_a_step_keeps_the_scroll_place_inside_its_code(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        story_step_open(&review, cx);
        let rows = review.read_with(cx, |review, _| review.story_row_items());
        cx.simulate_resize(gpui::size(px(1400.), px(400.)));
        review.read_with(cx, |review, _| review.story_scroll_to(rows[2]));
        redraw(cx);
        let before = review.read_with(cx, |review, _| review.story_scroll_top());

        workspace.update(cx, |workspace, cx| {
            workspace.set_story_mark(TaskId(0), "lookup-cell".to_owned(), 5, true, cx);
        });
        redraw(cx);
        let after = review.read_with(cx, |review, _| review.story_scroll_top());

        assert_eq!(before.item_ix, rows[2]);
        assert_eq!(after.item_ix, before.item_ix);
    }

    #[gpui::test]
    fn setting_a_story_mark_updates_the_story_at_once(cx: &mut TestAppContext) {
        let (workspace, cx, _reads, marked) = story_workspace(ReviewSource::Merged, unmarked, cx);
        crate::daemon::tests::wait_until(cx, |cx| {
            redraw(cx);
            story_marks(&workspace, cx) == Some(0)
        });

        workspace.update(cx, |workspace, cx| {
            workspace.set_story_mark(TaskId(0), "read-pty".to_owned(), 5, true, cx);
        });
        let at_once = story_marks(&workspace, cx);
        let sent = crate::daemon::tests::wait_until(cx, |cx| {
            redraw(cx);
            !marked.is_empty()
        });

        assert_eq!(at_once, Some(1));
        assert!(sent);
        assert_eq!(marked.try_recv().ok(), Some(("read-pty".to_owned(), true)));
    }

    fn wait_for_story(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) {
        let loaded = crate::daemon::tests::wait_until(cx, |cx| {
            redraw(cx);
            story_marks(workspace, cx).is_some()
        });

        assert!(loaded);
    }

    #[gpui::test]
    fn two_fast_checks_end_with_the_last_one_at_the_daemon_and_on_screen(cx: &mut TestAppContext) {
        let (workspace, cx, _reads, marked) = story_workspace(ReviewSource::Merged, unmarked, cx);
        wait_for_story(&workspace, cx);

        workspace.update(cx, |workspace, cx| {
            workspace.set_story_mark(TaskId(0), "read-pty".to_owned(), 5, true, cx);
            workspace.set_story_mark(TaskId(0), "read-pty".to_owned(), 5, false, cx);
        });
        let on_screen = story_marks(&workspace, cx);
        crate::daemon::tests::wait_until(cx, |cx| {
            redraw(cx);
            marked.len() >= 2
        });
        let sent: Vec<_> = marked.try_iter().collect();

        assert_eq!(on_screen, Some(0));
        assert_eq!(sent.last(), Some(&("read-pty".to_owned(), false)));
    }

    #[gpui::test]
    fn a_read_that_lands_during_a_save_keeps_the_pending_check(cx: &mut TestAppContext) {
        let (workspace, cx, _reads, _marked) = story_workspace(ReviewSource::Merged, unmarked, cx);
        wait_for_story(&workspace, cx);

        workspace.update(cx, |workspace, cx| {
            let pending = PendingMark {
                step: "read-pty".to_owned(),
                digest: 5,
                reviewed: true,
            };

            workspace
                .data
                .change_story(swarm_protocol::TaskId(7), &pending.clone().into());
            workspace
                .story_sync
                .queue(swarm_protocol::TaskId(7), pending);
            workspace.story_changed(swarm_protocol::TaskId(7), cx);
        });
        let both = crate::daemon::tests::wait_until(cx, |cx| {
            redraw(cx);
            story_marks(&workspace, cx) == Some(2)
        });

        assert!(
            both,
            "the read has one check and the pending one goes on top"
        );
    }

    #[gpui::test]
    fn a_check_without_a_connected_daemon_changes_nothing(cx: &mut TestAppContext) {
        let (workspace, cx, _reads, marked) = story_workspace(ReviewSource::Merged, unmarked, cx);
        wait_for_story(&workspace, cx);

        workspace.update(cx, |workspace, cx| {
            workspace.daemon = None;
            workspace.set_story_mark(TaskId(0), "read-pty".to_owned(), 5, true, cx);
        });

        assert_eq!(story_marks(&workspace, cx), Some(0));
        assert!(marked.is_empty());
    }

    #[gpui::test]
    fn a_failed_story_read_is_not_tried_again_on_every_notify(cx: &mut TestAppContext) {
        let (workspace, cx, reads, _marked) =
            story_workspace_replying(ReviewSource::Merged, |_| None, cx);
        crate::daemon::tests::wait_until(cx, |cx| {
            redraw(cx);
            reads.load(std::sync::atomic::Ordering::SeqCst) > 0
        });

        for _ in 0..5 {
            crate::daemon::tests::wait_a_little();
            workspace.update(cx, |_, cx| cx.notify());
            redraw(cx);
        }

        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[gpui::test]
    fn a_story_changed_event_retries_a_failed_story_read(cx: &mut TestAppContext) {
        let (workspace, cx, reads, _marked) = story_workspace_replying(
            ReviewSource::Merged,
            |read| (read > 0).then(|| unmarked(read)),
            cx,
        );
        crate::daemon::tests::wait_until(cx, |cx| {
            redraw(cx);
            reads.load(std::sync::atomic::Ordering::SeqCst) == 1
        });
        crate::daemon::tests::wait_a_little();
        redraw(cx);

        workspace.update(cx, |workspace, cx| {
            workspace.story_changed(swarm_protocol::TaskId(7), cx);
        });
        let loaded = crate::daemon::tests::wait_until(cx, |cx| {
            redraw(cx);
            story_marks(&workspace, cx).is_some()
        });

        assert!(loaded);
    }

    /// A Review on Merged where the first read finds no story and later reads find
    /// `story`, with the state of the task made.
    fn first_story_review(
        story: fn() -> StoryView,
        cx: &mut TestAppContext,
    ) -> (
        Entity<Workspace>,
        &mut VisualTestContext,
        Entity<ReviewView>,
    ) {
        let (workspace, cx, reads, _marked) = story_workspace_answering(
            ReviewSource::Merged,
            move |read| Some((read > 0).then(story)),
            cx,
        );
        let review = story_open(&workspace, cx);
        crate::daemon::tests::wait_until(cx, |cx| {
            redraw(cx);
            reads.load(std::sync::atomic::Ordering::SeqCst) == 1 && story_at(&review, cx).is_some()
        });
        assert_eq!(story_at(&review, cx).map(|at| at.0), Some(Mode::Files));

        (workspace, cx, review)
    }

    fn current_story() -> StoryView {
        let mut story = crate::review_model::sample_story(swarm_protocol::TaskId(7));
        story.fingerprint = 5;

        story
    }

    fn the_story_arrives(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) {
        workspace.update(cx, |workspace, cx| {
            workspace.story_changed(swarm_protocol::TaskId(7), cx);
        });
        crate::daemon::tests::wait_until(cx, |cx| {
            redraw(cx);
            story_marks(workspace, cx).is_some()
        });
        redraw(cx);
    }

    #[gpui::test]
    fn the_first_story_switches_review_to_story(cx: &mut TestAppContext) {
        let (workspace, cx, review) = first_story_review(current_story, cx);

        the_story_arrives(&workspace, cx);

        assert_eq!(
            story_at(&review, cx).map(|at| (at.0, at.1)),
            Some((Mode::Story, Page::Overview))
        );
    }

    #[gpui::test]
    fn the_first_story_keeps_the_mode_the_user_picked(cx: &mut TestAppContext) {
        let (workspace, cx, review) = first_story_review(current_story, cx);
        review.update(cx, |review, cx| review.story_set_mode(Mode::Files, cx));

        the_story_arrives(&workspace, cx);

        assert_eq!(story_at(&review, cx).map(|at| at.0), Some(Mode::Files));
    }

    type FirstStory = Option<(swarm_protocol::TaskId, StoryView)>;

    /// A Review on Files with the files of the sample task, before its first story.
    fn files_before_the_first_story(
        cx: &mut TestAppContext,
    ) -> (
        Entity<Workspace>,
        &mut VisualTestContext,
        Entity<ReviewView>,
        FirstStory,
    ) {
        let (workspace, cx) = setup(cx);
        let story = workspace.update(cx, |workspace, _| {
            let id = workspace.data.diff_id(TaskId(0))?;
            let story = workspace.data.stories.remove(&id)?;
            workspace.story_sync.loaded.insert(id);

            Some((id, (*story).clone()))
        });
        let review = story_open(&workspace, cx);
        assert_eq!(story_at(&review, cx).map(|at| at.0), Some(Mode::Files));

        (workspace, cx, review, story)
    }

    fn the_first_story_is_stored(
        workspace: &Entity<Workspace>,
        story: FirstStory,
        cx: &mut VisualTestContext,
    ) {
        workspace.update(cx, |workspace, cx| {
            if let Some((id, story)) = story {
                workspace.data.store_story(id, Some(story), &[]);
            }
            cx.notify();
        });
        redraw(cx);
    }

    #[gpui::test]
    fn the_first_story_does_not_switch_while_the_comment_box_is_open(cx: &mut TestAppContext) {
        let (workspace, cx, review, story) = files_before_the_first_story(cx);
        let row = first_line_row(&review, cx);
        click(leaked(format!("review-new-{row}")), cx);
        click(leaked(format!("review-add-{row}")), cx);
        assert!(review.read_with(cx, |review, _| review.composer_is_open()));

        the_first_story_is_stored(&workspace, story, cx);

        assert_eq!(story_at(&review, cx).map(|at| at.0), Some(Mode::Files));
    }

    #[gpui::test]
    fn the_first_story_does_not_switch_after_a_file_was_selected(cx: &mut TestAppContext) {
        let (workspace, cx, review, story) = files_before_the_first_story(cx);
        review.update(cx, |review, cx| review.select_file(1, cx));

        the_first_story_is_stored(&workspace, story, cx);

        assert_eq!(story_at(&review, cx).map(|at| at.0), Some(Mode::Files));
    }

    #[gpui::test]
    fn the_first_story_does_not_switch_after_a_file_card_was_collapsed(cx: &mut TestAppContext) {
        let (workspace, cx, review, story) = files_before_the_first_story(cx);
        review.update(cx, |review, cx| review.toggle_collapsed(0, cx));

        the_first_story_is_stored(&workspace, story, cx);

        assert_eq!(story_at(&review, cx).map(|at| at.0), Some(Mode::Files));
    }

    #[gpui::test]
    fn the_first_story_switches_when_the_user_only_looked_at_the_files(cx: &mut TestAppContext) {
        let (workspace, cx, review, story) = files_before_the_first_story(cx);

        the_first_story_is_stored(&workspace, story, cx);

        assert_eq!(story_at(&review, cx).map(|at| at.0), Some(Mode::Story));
    }

    #[gpui::test]
    fn a_story_that_is_not_current_does_not_switch_review(cx: &mut TestAppContext) {
        let (workspace, cx, review) = first_story_review(
            || crate::review_model::sample_stale_story(swarm_protocol::TaskId(7)),
            cx,
        );

        the_story_arrives(&workspace, cx);

        assert_eq!(story_at(&review, cx).map(|at| at.0), Some(Mode::Files));
    }

    #[gpui::test]
    fn a_story_that_replaces_another_does_not_switch_review(cx: &mut TestAppContext) {
        let (workspace, cx, _reads, _marked) =
            story_workspace(ReviewSource::Merged, |_| current_story(), cx);
        let review = story_open(&workspace, cx);
        crate::daemon::tests::wait_until(cx, |cx| {
            redraw(cx);
            story_marks(&workspace, cx).is_some()
        });
        redraw(cx);
        review.update(cx, |review, cx| review.story_set_mode(Mode::Files, cx));

        workspace.update(cx, |workspace, cx| {
            let mut replacing = current_story();
            replacing.marks.clear();
            workspace
                .data
                .store_story(swarm_protocol::TaskId(7), Some(replacing), &[]);
            cx.notify();
        });
        redraw(cx);

        assert_eq!(story_at(&review, cx).map(|at| at.0), Some(Mode::Files));
    }

    fn story_open(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Entity<ReviewView> {
        let review = open_review(workspace, cx);
        pick_source(workspace, ReviewSource::Merged, cx);

        review
    }

    fn story_at(
        review: &Entity<ReviewView>,
        cx: &VisualTestContext,
    ) -> Option<(Mode, Page, usize, Option<usize>)> {
        review.read_with(cx, |review, _| review.story_position())
    }

    /// The reviewed steps of the sample story.
    fn reviewed_steps(workspace: &Entity<Workspace>, cx: &VisualTestContext) -> Vec<String> {
        workspace.read_with(cx, |workspace, _| {
            workspace
                .data
                .story_marks(TaskId(0))
                .iter()
                .map(|mark| mark.step.clone())
                .collect()
        })
    }

    /// Opens the first flow with its first step selected and focus in the story.
    fn story_flow(review: &Entity<ReviewView>, cx: &mut VisualTestContext) {
        click("story-flow-row-0", cx);
        let handle = review.read_with(cx, |review, _| review.story_focus().clone());

        assert!(cx.update(|window, _| handle.is_focused(window)));
    }

    #[gpui::test]
    fn the_show_switch_is_on_merged_with_a_story_and_not_on_live(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        open_review(&workspace, cx);
        let on_live = cx.debug_bounds("review-show").is_some();

        pick_source(&workspace, ReviewSource::Merged, cx);
        let on_merged = cx.debug_bounds("review-show").is_some();

        assert!(!on_live);
        assert!(on_merged);
    }

    #[gpui::test]
    fn a_current_story_opens_on_the_story_overview(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);

        assert_eq!(
            story_at(&review, cx),
            Some((Mode::Story, Page::Overview, 0, None))
        );
        assert!(cx.debug_bounds("story-overview-row").is_some());
        assert!(cx.debug_bounds("review-style").is_none());
    }

    #[gpui::test]
    fn a_story_for_another_diff_opens_on_files(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        workspace.update(cx, |workspace, _| {
            let id = workspace.data.diff_id(TaskId(0));
            let story = workspace.data.story(TaskId(0));

            if let (Some(id), Some(story)) = (id, story) {
                let mut other = (*story).clone();
                other.fingerprint += 1;
                workspace.data.store_story(id, Some(other), &[]);
            }
        });
        let review = story_open(&workspace, cx);

        assert_eq!(story_at(&review, cx).map(|at| at.0), Some(Mode::Files));
        assert!(cx.debug_bounds("review-show").is_some());
        assert!(cx.debug_bounds("review-style").is_some());
    }

    #[gpui::test]
    fn a_story_that_opens_without_a_click_has_the_keys(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        review.update(cx, |review, cx| review.story_goto(Page::Flow(0), cx));
        redraw(cx);
        let handle = review.read_with(cx, |review, _| review.story_focus().clone());
        let focused = cx.update(|window, _| handle.is_focused(window));

        cx.simulate_keystrokes("j v");
        redraw(cx);

        assert!(focused);
        assert_eq!(story_at(&review, cx).map(|at| at.2), Some(1));
        assert!(reviewed_steps(&workspace, cx).contains(&"lookup-cell".to_owned()));
    }

    #[gpui::test]
    fn focus_follows_the_shown_body_when_the_mode_changes(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        let story = review.read_with(cx, |review, _| review.story_focus().clone());
        let files = review.read_with(cx, |review, _| review.body_focus.clone());

        review.update(cx, |review, cx| review.story_set_mode(Mode::Files, cx));
        redraw(cx);
        let on_files = cx.update(|window, _| files.is_focused(window));
        review.update(cx, |review, cx| review.story_set_mode(Mode::Story, cx));
        redraw(cx);
        let on_story = cx.update(|window, _| story.is_focused(window));

        assert!(on_files);
        assert!(on_story);
    }

    #[gpui::test]
    fn the_first_story_after_the_diff_switches_the_view_to_story(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let story = workspace.update(cx, |workspace, _| {
            let id = workspace.data.diff_id(TaskId(0))?;
            let story = workspace.data.stories.remove(&id)?;
            workspace.story_sync.loaded.insert(id);

            Some((id, (*story).clone()))
        });
        let review = story_open(&workspace, cx);
        let before = story_at(&review, cx).map(|at| at.0);
        let switch_before = cx.debug_bounds("review-show").is_some();

        workspace.update(cx, |workspace, cx| {
            if let Some((id, story)) = story {
                workspace.data.store_story(id, Some(story), &[]);
            }
            cx.notify();
        });
        redraw(cx);

        assert_eq!(before, Some(Mode::Files));
        assert!(!switch_before);
        assert_eq!(story_at(&review, cx).map(|at| at.0), Some(Mode::Story));
        assert!(cx.debug_bounds("review-show").is_some());
    }

    #[gpui::test]
    fn c_does_not_open_a_box_on_the_hidden_files_view(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        story_flow(&review, cx);

        cx.simulate_keystrokes("c");
        redraw(cx);

        assert!(!review.read_with(cx, |review, _| review.composer_is_open()));
    }

    #[gpui::test]
    fn the_pick_of_the_user_stays_when_the_input_rebuilds(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        review.update(cx, |review, cx| review.story_set_mode(Mode::Files, cx));
        redraw(cx);

        workspace.update(cx, |workspace, cx| {
            workspace.set_story_mark(TaskId(0), "read-pty".to_owned(), 5, true, cx);
        });
        redraw(cx);

        assert_eq!(story_at(&review, cx).map(|at| at.0), Some(Mode::Files));
    }

    #[gpui::test]
    fn picking_a_flow_in_the_nav_shows_its_steps(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);

        click("story-flow-row-1", cx);

        assert_eq!(
            story_at(&review, cx),
            Some((Mode::Story, Page::Flow(1), 7, None))
        );
        assert!(cx.debug_bounds("story-step-7").is_some());
        assert!(cx.debug_bounds("story-step-0").is_none());
    }

    #[gpui::test]
    fn the_flow_keys_move_between_flows_and_stop_at_the_ends(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        story_flow(&review, cx);
        let page = |cx: &VisualTestContext| story_at(&review, cx).map(|at| at.1);

        cx.simulate_keystrokes("[");
        let at_start = page(cx);
        cx.simulate_keystrokes("]");
        cx.simulate_keystrokes("]");
        let at_end = page(cx);
        cx.simulate_keystrokes("]");
        let past_end = page(cx);
        cx.simulate_keystrokes("[");
        let back = page(cx);

        assert_eq!(at_start, Some(Page::Flow(0)));
        assert_eq!(at_end, Some(Page::Flow(2)));
        assert_eq!(past_end, Some(Page::Flow(2)));
        assert_eq!(back, Some(Page::Flow(1)));
    }

    #[gpui::test]
    fn j_and_k_move_the_selected_step_and_stop_at_the_ends(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        story_flow(&review, cx);
        let selected = |cx: &VisualTestContext| story_at(&review, cx).map(|at| at.2);

        cx.simulate_keystrokes("k");
        let before_first = selected(cx);
        cx.simulate_keystrokes("j j");
        let second_next = selected(cx);
        for _ in 0..10 {
            cx.simulate_keystrokes("j");
        }
        let last = selected(cx);

        assert_eq!(before_first, Some(0));
        assert_eq!(second_next, Some(2));
        assert_eq!(last, Some(6), "the last step of the first flow");
    }

    #[gpui::test]
    fn o_opens_and_closes_the_step_and_opening_another_closes_the_first(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        story_flow(&review, cx);
        let open = |cx: &VisualTestContext| story_at(&review, cx).and_then(|at| at.3);

        cx.simulate_keystrokes("o");
        let first = open(cx);
        cx.simulate_keystrokes("j o");
        let second = open(cx);
        cx.simulate_keystrokes("o");
        let closed = open(cx);

        assert_eq!(first, Some(0));
        assert_eq!(second, Some(1));
        assert_eq!(closed, None);
    }

    #[gpui::test]
    fn v_sets_and_clears_the_check_of_the_selected_step(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        story_flow(&review, cx);
        cx.simulate_keystrokes("j");
        let before = reviewed_steps(&workspace, cx);

        cx.simulate_keystrokes("v");
        redraw(cx);
        let marked = reviewed_steps(&workspace, cx);
        cx.simulate_keystrokes("v");
        redraw(cx);
        let cleared = reviewed_steps(&workspace, cx);

        assert!(!before.contains(&"lookup-cell".to_owned()));
        assert!(marked.contains(&"lookup-cell".to_owned()));
        assert_eq!(cleared, before);
    }

    #[gpui::test]
    fn the_checkbox_sets_and_clears_the_check_of_its_step(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        story_flow(&review, cx);

        click("story-check-1", cx);
        let marked = reviewed_steps(&workspace, cx).contains(&"lookup-cell".to_owned());
        click("story-check-1", cx);
        let cleared = !reviewed_steps(&workspace, cx).contains(&"lookup-cell".to_owned());

        assert!(marked);
        assert!(cleared);
    }

    #[gpui::test]
    fn the_button_of_an_open_step_sets_and_clears_its_check(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        story_flow(&review, cx);
        cx.simulate_resize(gpui::size(px(1400.), px(3000.)));
        cx.simulate_keystrokes("j o");
        redraw(cx);

        click("story-mark-1", cx);
        let marked = reviewed_steps(&workspace, cx).contains(&"lookup-cell".to_owned());
        click("story-mark-1", cx);
        let cleared = !reviewed_steps(&workspace, cx).contains(&"lookup-cell".to_owned());

        assert!(marked);
        assert!(cleared);
    }

    #[gpui::test]
    fn code_reviewed_in_another_step_folds_until_show(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        story_flow(&review, cx);
        cx.simulate_resize(gpui::size(px(1400.), px(3000.)));
        cx.simulate_keystrokes("j o");
        let folded = review.read_with(cx, |review, _| review.story_has_fold());
        review.update(cx, |review, _| review.story_scroll_to_fold());
        redraw(cx);

        click("story-show-1-1", cx);
        let still_folded = review.read_with(cx, |review, _| review.story_has_fold());

        assert!(folded);
        assert!(!still_folded);
    }

    #[gpui::test]
    fn step_rows_say_their_place_lane_change_and_check(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        story_flow(&review, cx);

        let (role, label, selected) = review.update(cx, |review, cx| review.story_step_node(1, cx));

        assert_eq!(role, Some(Role::ListItem));
        assert_eq!(
            label.as_deref(),
            Some("Step 2 of 7, Look up the cell, App, changed, not reviewed, 1 finding")
        );
        assert_eq!(selected, Some(false));
    }

    /// The order of the dots of a flow in the map, as sample steps.
    fn sample_map_order(flow: usize) -> (Vec<usize>, StoryModel) {
        let story = crate::review_model::sample_story(swarm_protocol::TaskId(0));
        let marks = story.marks.clone();
        let model = StoryModel::new(Rc::new(story), &marks).expect("the sample story matches");

        (model.map_order(flow), model)
    }

    fn focus_dot(review: &Entity<ReviewView>, row: usize, col: usize, cx: &mut VisualTestContext) {
        let handle = review.read_with(cx, |review, _| review.story_dot_focus(row, col));

        cx.update(|window, cx| handle.focus(window, cx));
        redraw(cx);
    }

    #[gpui::test]
    fn the_flow_map_has_a_row_per_flow_and_a_dot_per_step_in_lane_order(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        story_open(&workspace, cx);
        let (_, model) = sample_map_order(0);
        let dot_x = |step: usize, cx: &mut VisualTestContext| {
            let selector: &'static str = Box::leak(format!("story-dot-{step}").into_boxed_str());

            cx.debug_bounds(selector).map(|bounds| bounds.origin.x)
        };

        let rows = ["story-map-flow-0", "story-map-flow-1", "story-map-flow-2"]
            .iter()
            .all(|row| cx.debug_bounds(row).is_some());
        let first_flow = (0..model.flows.len())
            .map(|flow| model.map_order(flow))
            .map(|order| {
                order
                    .iter()
                    .map(|step| dot_x(*step, cx))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let every_dot_is_there = first_flow.iter().flatten().all(Option::is_some);
        let in_order = first_flow
            .iter()
            .all(|xs| xs.windows(2).all(|pair| pair[0] < pair[1]));

        assert!(rows);
        assert_eq!(first_flow.iter().map(Vec::len).sum::<usize>(), 14);
        assert!(every_dot_is_there);
        assert!(in_order);
    }

    #[gpui::test]
    fn a_dot_says_its_step_and_check_and_its_flow_button_says_the_progress(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);

        let reviewed = review.update(cx, |review, cx| review.story_dot_node((0, 0), 0, cx));
        let open = review.update(cx, |review, cx| review.story_dot_node((0, 1), 1, cx));

        assert_eq!(reviewed.0, Some(Role::Button));
        assert_eq!(
            reviewed.1.as_deref(),
            Some("Step 1, Paint the grid element, reviewed")
        );
        assert_eq!(
            open.1.as_deref(),
            Some("Step 2, Look up the cell, not reviewed")
        );
    }

    #[gpui::test]
    fn the_arrow_keys_move_the_active_dot_of_the_map(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        let active = |cx: &VisualTestContext| review.read_with(cx, |r, _| r.story_active_dot());
        focus_dot(&review, 0, 0, cx);

        cx.simulate_keystrokes("right");
        let right = active(cx);
        cx.simulate_keystrokes("down");
        let down = active(cx);
        cx.simulate_keystrokes("end");
        let end = active(cx);
        cx.simulate_keystrokes("home");
        let home = active(cx);
        cx.simulate_keystrokes("up");
        let up = active(cx);

        assert_eq!(right, (0, 1));
        assert_eq!(down, (1, 1));
        assert_eq!(end, (1, 3));
        assert_eq!(home, (1, 0));
        assert_eq!(up, (0, 0));
    }

    fn leaked(selector: String) -> &'static str {
        Box::leak(selector.into_boxed_str())
    }

    /// A Review on the Overview of the wide story, in a window `width` px wide.
    fn wide_story_overview(
        width: f32,
        cx: &mut TestAppContext,
    ) -> (Entity<ReviewView>, &mut VisualTestContext) {
        wide_story_overview_sized(width, 1000., cx)
    }

    fn wide_story_overview_sized(
        width: f32,
        height: f32,
        cx: &mut TestAppContext,
    ) -> (Entity<ReviewView>, &mut VisualTestContext) {
        let (workspace, cx, _reads, _sent) = story_workspace(
            ReviewSource::Merged,
            |_| crate::review_model::sample_wide_story(swarm_protocol::TaskId(7)),
            cx,
        );
        cx.simulate_resize(gpui::size(px(width), px(height)));
        crate::daemon::tests::wait_until(cx, |cx| {
            redraw(cx);
            story_marks(&workspace, cx).is_some()
        });
        let review = workspace.read_with(cx, |workspace, _| workspace.review.clone());
        review.update(cx, |review, cx| review.story_set_mode(Mode::Story, cx));
        redraw(cx);
        redraw(cx);

        (review, cx)
    }

    #[gpui::test]
    fn long_lane_labels_stay_in_their_own_columns(cx: &mut TestAppContext) {
        let (_review, cx) = wide_story_overview(1512., cx);
        let heads: Vec<_> = (0..5)
            .filter_map(|lane| cx.debug_bounds(leaked(format!("story-map-lane-{lane}"))))
            .collect();
        let labels: Vec<_> = (0..5)
            .filter_map(|lane| cx.debug_bounds(leaked(format!("story-map-lane-label-{lane}"))))
            .collect();

        let map = cx.debug_bounds("story-flow-map").map(|map| map.size.width);

        assert!(map.is_some_and(|width| (px(570.)..px(590.)).contains(&width)));
        assert_eq!(heads.len(), 5);
        assert_eq!(labels.len(), 5);
        assert!(
            heads
                .windows(2)
                .all(|pair| pair[0].right() <= pair[1].left())
        );
        assert!(
            heads
                .iter()
                .zip(&labels)
                .all(|(head, label)| head.contains(&label.origin) && label.right() <= head.right())
        );
    }

    #[gpui::test]
    fn the_dots_of_a_cell_stay_on_one_line(cx: &mut TestAppContext) {
        let (_review, cx) = wide_story_overview(1512., cx);
        let (_, model) = sample_map_order(0);
        let wide = crate::review_model::sample_wide_story(swarm_protocol::TaskId(0));
        let marks = wide.marks.clone();
        let model = StoryModel::new(Rc::new(wide), &marks).unwrap_or(model);
        let in_lane: Vec<usize> = model
            .map_order(0)
            .into_iter()
            .filter(|step| model.steps.get(*step).is_some_and(|at| at.lane == 1))
            .collect();
        let ys: Vec<_> = in_lane
            .iter()
            .filter_map(|step| cx.debug_bounds(leaked(format!("story-dot-{step}"))))
            .map(|bounds| bounds.origin.y)
            .collect();

        assert_eq!(in_lane.len(), 5);
        assert_eq!(ys.len(), 5);
        assert!(ys.windows(2).all(|pair| pair[0] == pair[1]));
    }

    #[gpui::test]
    fn a_wide_map_keeps_a_wide_flow_column_without_scrolling(cx: &mut TestAppContext) {
        let (review, cx) = setup_overview_of_sample(cx);
        let map = cx.debug_bounds("story-flow-map");
        let title = cx.debug_bounds("story-map-flow-0");
        let max = review.read_with(cx, |review, _| review.story_map_max_offset());

        assert!(map.is_some_and(|map| map.size.width > px(580.)));
        assert!(title.is_some_and(|title| title.size.width > px(160.)));
        assert_eq!(max, px(0.));
    }

    fn setup_overview_of_sample(
        cx: &mut TestAppContext,
    ) -> (Entity<ReviewView>, &mut VisualTestContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);

        (review, cx)
    }

    fn scroll_over_map(delta: gpui::Point<gpui::Pixels>, cx: &mut VisualTestContext) {
        let position = cx
            .debug_bounds("story-flow-map")
            .map_or_else(gpui::Point::default, |map| map.center());

        cx.simulate_event(gpui::ScrollEvent {
            position,
            delta: gpui::ScrollDelta::Pixels(delta),
            modifiers: Modifiers::none(),
            touch_phase: gpui::TouchPhase::Moved,
            source: gpui::ScrollSource::Pointer,
        });
        redraw(cx);
    }

    fn title_top(cx: &mut VisualTestContext) -> Option<gpui::Pixels> {
        cx.debug_bounds("story-title").map(|bounds| bounds.origin.y)
    }

    #[gpui::test]
    fn a_vertical_scroll_over_the_map_moves_the_page_and_not_the_map(cx: &mut TestAppContext) {
        let (review, cx) = wide_story_overview_sized(1100., 700., cx);
        let top = title_top(cx);

        scroll_over_map(gpui::point(px(0.), px(-60.)), cx);

        assert_eq!(
            review.read_with(cx, |review, _| review.story_map_offset()),
            px(0.)
        );
        assert!(title_top(cx) < top, "{:?} {top:?}", title_top(cx));
    }

    #[gpui::test]
    fn a_horizontal_scroll_over_the_map_moves_the_map_and_not_the_page(cx: &mut TestAppContext) {
        let (review, cx) = wide_story_overview_sized(1100., 700., cx);
        let top = title_top(cx);

        scroll_over_map(gpui::point(px(-60.), px(0.)), cx);

        assert!(review.read_with(cx, |review, _| review.story_map_offset()) < px(0.));
        assert_eq!(title_top(cx), top);
    }

    #[gpui::test]
    fn focusing_a_flow_title_scrolls_the_map_back_to_the_left(cx: &mut TestAppContext) {
        let (review, cx) = wide_story_overview(1100., cx);
        scroll_over_map(gpui::point(px(-60.), px(0.)), cx);
        let scrolled = review.read_with(cx, |review, _| review.story_map_offset());
        let handle = review.read_with(cx, |review, _| review.story_title_focus(0));

        cx.update(|window, cx| handle.focus(window, cx));
        redraw(cx);

        assert!(scrolled < px(0.));
        assert_eq!(
            review.read_with(cx, |review, _| review.story_map_offset()),
            px(0.)
        );
    }

    #[gpui::test]
    fn the_flow_column_does_not_take_all_the_extra_width_of_a_wide_map(cx: &mut TestAppContext) {
        let (_review, cx) = wide_story_overview(2400., cx);
        let map = cx.debug_bounds("story-flow-map");
        let lane = cx.debug_bounds("story-map-lane-0");

        let column = map
            .zip(lane)
            .map(|(map, lane)| lane.origin.x - map.origin.x);
        let lane = lane.map(|lane| lane.size.width);

        assert!(map.is_some_and(|map| map.size.width > px(1300.)), "{map:?}");
        assert!(
            column
                .zip(lane)
                .is_some_and(|(column, lane)| column <= lane * 2.),
            "{column:?} {lane:?}"
        );
    }

    #[gpui::test]
    fn the_map_fades_the_edge_that_hides_content(cx: &mut TestAppContext) {
        let (_review, cx) = wide_story_overview(1100., cx);
        let at_start = (
            cx.debug_bounds("story-flow-map-fade-left").is_some(),
            cx.debug_bounds("story-flow-map-fade-right").is_some(),
        );

        scroll_over_map(gpui::point(px(-60.), px(0.)), cx);
        let between = (
            cx.debug_bounds("story-flow-map-fade-left").is_some(),
            cx.debug_bounds("story-flow-map-fade-right").is_some(),
        );

        scroll_over_map(gpui::point(px(-5000.), px(0.)), cx);
        let at_end = (
            cx.debug_bounds("story-flow-map-fade-left").is_some(),
            cx.debug_bounds("story-flow-map-fade-right").is_some(),
        );

        assert_eq!(at_start, (false, true));
        assert_eq!(between, (true, true));
        assert_eq!(at_end, (true, false));
    }

    #[gpui::test]
    fn a_map_that_fits_has_no_fade(cx: &mut TestAppContext) {
        let (_review, cx) = setup_overview_of_sample(cx);

        assert!(cx.debug_bounds("story-flow-map-fade-left").is_none());
        assert!(cx.debug_bounds("story-flow-map-fade-right").is_none());
    }

    #[gpui::test]
    fn focusing_a_dot_scrolled_out_of_view_scrolls_it_in(cx: &mut TestAppContext) {
        let (review, cx) = wide_story_overview(1100., cx);
        let max = review.read_with(cx, |review, _| review.story_map_max_offset());
        let last = review.read_with(cx, |review, _| review.story_map_last_dot_of_row(0));
        let before = review.read_with(cx, |review, _| review.story_map_offset());

        focus_dot(&review, 0, last, cx);
        redraw(cx);
        let after = review.read_with(cx, |review, _| review.story_map_offset());

        assert!(max > px(0.), "the map should scroll");
        assert_eq!(before, px(0.));
        assert!(after < px(0.), "{after:?}");
    }

    #[gpui::test]
    fn the_arrow_keys_still_move_between_dots_in_a_scrolling_map(cx: &mut TestAppContext) {
        let (review, cx) = wide_story_overview(1100., cx);
        focus_dot(&review, 0, 0, cx);

        cx.simulate_keystrokes("right");

        assert_eq!(
            review.read_with(cx, |review, _| review.story_active_dot()),
            (0, 1)
        );
    }

    #[gpui::test]
    fn enter_on_a_dot_opens_its_step_on_its_flow_page(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        let (order, _) = sample_map_order(0);
        focus_dot(&review, 0, 2, cx);

        press_enter(cx);
        redraw(cx);

        assert_eq!(
            story_at(&review, cx),
            Some((Mode::Story, Page::Flow(0), order[2], Some(order[2])))
        );
        let handle = review.read_with(cx, |review, _| review.story_focus().clone());
        assert!(cx.update(|window, _| handle.is_focused(window)));
    }

    #[gpui::test]
    fn clicking_a_dot_opens_its_step_on_its_flow_page(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);

        click("story-dot-8", cx);

        assert_eq!(
            story_at(&review, cx),
            Some((Mode::Story, Page::Flow(1), 8, Some(8)))
        );
        assert!(cx.debug_bounds("story-step-8").is_some());
    }

    #[gpui::test]
    fn the_flow_map_is_one_tab_stop_on_overview(cx: &mut TestAppContext) {
        use gpui::Focusable as _;

        let (workspace, cx) = setup(cx);
        story_open(&workspace, cx);
        let root = workspace.read_with(cx, Workspace::focus_handle);

        let mut stops = swarm_ui::test_support::tab_walk(cx, &root, "tab");
        let first = stops
            .iter()
            .position(|stop| stop == "Button Overview")
            .unwrap_or(0);
        stops.rotate_left(first);
        let frame = "Button The terminal paints a frame, 1 of 7 reviewed";
        let positions: Vec<usize> = stops
            .iter()
            .enumerate()
            .filter(|(_, stop)| stop.as_str() == frame)
            .map(|(index, _)| index)
            .collect();
        let dots: Vec<usize> = stops
            .iter()
            .enumerate()
            .filter(|(_, stop)| stop.starts_with("Button Step "))
            .map(|(index, _)| index)
            .collect();
        let story = stops.iter().position(|stop| stop == "RadioButton Story");

        assert_eq!(positions.len(), 2, "{stops:?}");
        assert_eq!(dots.len(), 1, "{stops:?}");
        assert!(story.is_some_and(|story| story < positions[1]), "{stops:?}");
        assert!(positions[1] < dots[0], "{stops:?}");
        assert!(
            stops
                .iter()
                .any(|stop| stop == "Button Other changes, 2 files"),
            "{stops:?}"
        );
        assert_named(&stops);
    }

    /// The scroll place of the body is on the header of the file.
    fn body_at_file(review: &Entity<ReviewView>, file: usize, cx: &VisualTestContext) -> bool {
        review.read_with(cx, |review, _| {
            let top = review.body_list.logical_scroll_top().item_ix;

            review.body.headers.get(file).copied().flatten() == Some(top)
        })
    }

    #[gpui::test]
    fn an_other_change_row_shows_its_file_in_files(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        let manifest = file_named(
            &workspace,
            ReviewSource::Merged,
            "crates/swarm-term/Cargo.toml",
            cx,
        );

        click("story-other-1", cx);

        assert_eq!(story_at(&review, cx).map(|at| at.0), Some(Mode::Files));
        assert_eq!(
            review.read_with(cx, |r, _| r.selected_file()),
            Some(manifest)
        );
        assert!(body_at_file(&review, manifest, cx));
    }

    #[gpui::test]
    fn the_other_changes_row_of_the_nav_shows_the_first_file_in_files(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        review.update(cx, |review, cx| review.select_file(3, cx));

        click("story-other-row", cx);

        assert_eq!(story_at(&review, cx).map(|at| at.0), Some(Mode::Files));
        assert_eq!(review.read_with(cx, |r, _| r.selected_file()), Some(0));
        assert!(body_at_file(&review, 0, cx));
    }

    #[gpui::test]
    fn a_file_card_shows_the_reason_on_merged_with_a_story_and_not_on_live(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = setup(cx);
        use_source(&workspace, ReviewSource::Merged, cx);
        let on_merged = cx.debug_bounds("review-other-0").is_some();

        use_source(&workspace, ReviewSource::Live, cx);
        let lock = file_named(&workspace, ReviewSource::Live, "Cargo.lock", cx);
        let review = open_review(&workspace, cx);
        review.update(cx, |review, cx| review.select_file(lock, cx));
        redraw(cx);
        let card = cx.debug_bounds("review-fold-3").is_some();
        let on_live = cx.debug_bounds("review-other-3").is_some();

        assert!(on_merged);
        assert_eq!(lock, 3);
        assert!(card, "the card of the lock file is not on screen");
        assert!(!on_live);
    }

    #[gpui::test]
    fn tab_in_the_story_visits_the_nav_the_switches_the_steps_and_their_controls(
        cx: &mut TestAppContext,
    ) {
        use gpui::Focusable as _;

        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        story_flow(&review, cx);
        let root = workspace.read_with(cx, Workspace::focus_handle);

        let mut stops = swarm_ui::test_support::tab_walk(cx, &root, "tab");
        let first = stops
            .iter()
            .position(|stop| stop == "Button Overview")
            .unwrap_or(0);
        stops.rotate_left(first);
        let at = |name: &str| stops.iter().position(|stop| stop == name);
        let order = [
            at("Button Overview"),
            at("RadioButton Story"),
            at("RadioButton Merged"),
            at("List Steps"),
            at("Button Paint the grid element"),
            at("CheckBox Reviewed, step 1"),
            at("Button Look up the cell"),
        ];

        assert!(order.iter().all(Option::is_some), "{stops:?}");
        assert!(order.is_sorted(), "{stops:?}");
        assert!(
            stops
                .iter()
                .any(|stop| stop.starts_with("Button The terminal paints a frame")),
            "{stops:?}"
        );
        assert_named(&stops);
    }

    /// Opens flow 1 with its second step open, in a window tall enough to show all of it.
    fn story_step_open(review: &Entity<ReviewView>, cx: &mut VisualTestContext) {
        story_flow(review, cx);
        cx.simulate_resize(gpui::size(px(1400.), px(3000.)));
        cx.simulate_keystrokes("j o");
        redraw(cx);
    }

    fn row_pick(item: usize) -> &'static str {
        Box::leak(format!("story-pick-{item}").into_boxed_str())
    }

    fn row_add(item: usize) -> &'static str {
        Box::leak(format!("story-add-{item}").into_boxed_str())
    }

    fn thread_of(id: CommentId) -> &'static str {
        Box::leak(format!("comment-thread-{}", id.0).into_boxed_str())
    }

    fn type_and_add(text: &str, cx: &mut VisualTestContext) {
        cx.simulate_input(text);
        click("comment-submit", cx);
        cx.run_until_parked();
        redraw(cx);
    }

    fn newest_comment(workspace: &Entity<Workspace>, cx: &VisualTestContext) -> ReviewComment {
        comments_of(workspace, cx)
            .into_iter()
            .max_by_key(|comment| comment.id.0)
            .expect("the sample has comments")
    }

    #[gpui::test]
    fn c_on_a_story_code_row_opens_the_box_with_the_anchor_of_that_row(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        story_step_open(&review, cx);

        cx.simulate_keystrokes("c");
        redraw(cx);
        let edge = review.read_with(cx, |review, _| review.composer_anchor());
        cx.simulate_keystrokes("escape");

        let deleted = review.read_with(cx, |review, _| review.story_row_of(DiffLineKind::Deleted));
        click(row_pick(deleted.expect("the step has a deleted row")), cx);
        cx.simulate_keystrokes("c");
        redraw(cx);
        let old = review.read_with(cx, |review, _| review.composer_anchor());

        let Some(CommentAnchor::Line(edge)) = edge else {
            panic!("no line box on the first row: {edge:?}");
        };
        assert_eq!(edge.path, PathBuf::from("crates/swarm-term/src/grid.rs"));
        assert_eq!(
            edge.worktree,
            PathBuf::from("/work/swarm/terminal-renderer")
        );
        assert_eq!((edge.side, edge.line), (DiffSide::New, 40));
        assert_eq!(
            edge.text,
            "        let cell_0 = grid.cell(row, column + 0);"
        );
        assert_eq!(edge.before, None);
        assert_eq!(
            edge.after.as_deref(),
            Some("        let cell_1 = grid.cell(row, column + 1);")
        );

        let Some(CommentAnchor::Line(old)) = old else {
            panic!("no line box on the deleted row: {old:?}");
        };
        assert_eq!((old.side, old.line), (DiffSide::Old, 43));
        assert_eq!(old.text, "        paint_cell(cell_0, cx);");
    }

    #[gpui::test]
    fn a_line_comment_made_in_the_story_waits_as_pending_and_shows_in_story_and_files(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        story_step_open(&review, cx);
        let before = review.read_with(cx, |review, _| review.story_thread_items().0);
        let pending = count_comments(&comments_of(&workspace, cx)).pending;

        cx.simulate_keystrokes("c");
        redraw(cx);
        let under_row = review.read_with(cx, |review, _| review.story_has_box_row());
        type_and_add("Why this first?", cx);
        let made = newest_comment(&workspace, cx);
        let after = review.read_with(cx, |review, _| review.story_thread_items().0);
        let closed = !review.read_with(cx, |review, _| review.composer_is_open());
        review.update(cx, |review, cx| review.story_set_mode(Mode::Files, cx));
        redraw(cx);
        let in_files = review.read_with(cx, |review, _| review.thread_places().len());

        assert!(under_row, "the box has no row under its line");
        assert!(closed);
        assert_eq!(
            count_comments(&comments_of(&workspace, cx)).pending,
            pending + 1
        );
        assert_eq!(
            (made.state, made.source, made.body.as_str()),
            (
                swarm_protocol::CommentState::Pending,
                ReviewSource::Merged,
                "Why this first?"
            )
        );
        assert_eq!(after, before + 1);
        assert!(in_files >= 3, "the comment is not in Files");
    }

    #[gpui::test]
    fn the_up_and_down_keys_move_the_story_line_cursor_and_stop_at_the_ends(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        story_step_open(&review, cx);
        let rows = review.read_with(cx, |review, _| review.story_row_items().len());
        let cursor =
            |cx: &VisualTestContext| review.read_with(cx, |review, _| review.story_cursor());

        let none = cursor(cx);
        cx.simulate_keystrokes("down");
        let first = cursor(cx);
        cx.simulate_keystrokes("up");
        let still_first = cursor(cx);
        for _ in 0..rows + 3 {
            cx.simulate_keystrokes("down");
        }
        let last = cursor(cx);
        cx.simulate_keystrokes("up");
        let above = cursor(cx);

        assert_eq!(none, None);
        assert_eq!(first, Some((1, 0, 0, 0)));
        assert_eq!(still_first, first);
        assert!(rows > 3);
        assert_eq!(last, Some((1, 0, 0, rows - 1)));
        assert_eq!(above, Some((1, 0, 0, rows - 2)));
    }

    #[gpui::test]
    fn the_number_cell_selects_a_story_row_and_the_plus_opens_the_box(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        story_step_open(&review, cx);
        let rows = review.read_with(cx, |review, _| review.story_row_items());
        let second = rows[1];

        click(row_pick(second), cx);
        let cursor = review.read_with(cx, |review, _| review.story_cursor());
        click(row_add(second), cx);
        let anchor = review.read_with(cx, |review, _| review.composer_anchor());

        assert_eq!(cursor, Some((1, 0, 0, 1)));
        assert!(
            matches!(&anchor, Some(CommentAnchor::Line(line)) if line.line == 41),
            "{anchor:?}"
        );
    }

    #[gpui::test]
    fn the_comment_button_and_shift_c_open_the_step_box_and_it_waits_as_pending(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        story_flow(&review, cx);
        cx.simulate_resize(gpui::size(px(1400.), px(3000.)));
        let pending = count_comments(&comments_of(&workspace, cx)).pending;

        cx.simulate_keystrokes("shift-c");
        redraw(cx);
        let opened = story_at(&review, cx).and_then(|at| at.3);
        let anchor = review.read_with(cx, |review, _| review.composer_anchor());
        type_and_add("Say more", cx);
        let made = newest_comment(&workspace, cx);

        cx.simulate_keystrokes("j");
        redraw(cx);
        cx.simulate_keystrokes("o");
        redraw(cx);
        click("story-comment-1", cx);
        let by_button = review.read_with(cx, |review, _| review.composer_anchor());
        let shown = review.read_with(cx, |review, _| review.story_thread_items().1);

        assert_eq!(opened, Some(0));
        assert!(
            matches!(
                &anchor,
                Some(CommentAnchor::Step(step))
                    if step.step.as_deref() == Some("paint-element")
                        && step.title == "Paint the grid element"
                        && !step.code.is_empty()
                        && step.finding.is_none()
            ),
            "{anchor:?}"
        );
        assert_eq!(
            count_comments(&comments_of(&workspace, cx)).pending,
            pending + 1
        );
        assert_eq!(
            (made.state, made.source),
            (swarm_protocol::CommentState::Pending, ReviewSource::Merged)
        );
        assert!(matches!(made.anchor, CommentAnchor::Step(_)));
        assert!(
            matches!(&by_button, Some(CommentAnchor::Step(step)) if step.step.as_deref() == Some("lookup-cell")),
            "{by_button:?}"
        );
        assert_eq!(shown, 1, "the step comment of the sample shows in its step");
    }

    #[gpui::test]
    fn request_changes_sends_step_and_story_comments_with_the_line_comments(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        story_flow(&review, cx);
        cx.simulate_resize(gpui::size(px(1400.), px(3000.)));
        cx.simulate_keystrokes("shift-c");
        redraw(cx);
        type_and_add("Say more", cx);

        click("review-request-changes", cx);
        let counts = count_comments(&comments_of(&workspace, cx));
        let steps_sent = comments_of(&workspace, cx)
            .iter()
            .filter(|comment| matches!(comment.anchor, CommentAnchor::Step(_)))
            .all(|comment| comment.state != swarm_protocol::CommentState::Pending);

        assert_eq!(counts.pending, 0);
        assert!(steps_sent);
    }

    #[gpui::test]
    fn the_overview_comment_button_adds_a_story_comment_shown_on_overview(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        let sample = thread_of(CommentId(9));

        click("story-comment-story", cx);
        let anchor = review.read_with(cx, |review, _| review.composer_anchor());
        type_and_add("A second note", cx);
        let made = newest_comment(&workspace, cx);

        assert!(
            cx.debug_bounds(sample).is_some(),
            "the sample story comment"
        );
        assert!(
            cx.debug_bounds(thread_of(made.id)).is_some(),
            "the new comment"
        );
        assert!(
            matches!(&anchor, Some(CommentAnchor::Step(step)) if step.step.is_none() && step.code.is_empty()),
            "{anchor:?}"
        );
        assert_eq!(made.state, swarm_protocol::CommentState::Pending);
    }

    #[gpui::test]
    fn an_outdated_step_comment_shows_under_outdated_with_its_row_and_count(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        let row = cx.debug_bounds("story-outdated-row").is_some();

        click("story-outdated-row", cx);
        let page = story_at(&review, cx).map(|at| at.1);
        let listed = cx.debug_bounds(thread_of(CommentId(10))).is_some();
        let title = cx.debug_bounds("story-outdated-title").is_some();

        workspace.update(cx, |workspace, cx| {
            workspace.comment_event(
                &CommentEvent::Deleted {
                    task: swarm_protocol::TaskId(0),
                    id: CommentId(10),
                },
                cx,
            );
        });
        redraw(cx);
        let gone = cx.debug_bounds("story-outdated-row").is_none();
        let back = story_at(&review, cx).map(|at| at.1);

        assert!(row);
        assert_eq!(page, Some(Page::Outdated));
        assert!(listed && title);
        assert!(gone, "no outdated comments, no row");
        assert_eq!(back, Some(Page::Overview));
    }

    #[gpui::test]
    fn a_draft_survives_moving_the_box_between_a_line_and_a_step(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        story_step_open(&review, cx);

        cx.simulate_keystrokes("c");
        redraw(cx);
        cx.simulate_input("line draft");
        click("story-comment-1", cx);
        let on_step = review.read_with(cx, ReviewView::composer_text);
        cx.simulate_input("step draft");
        review.update(cx, ReviewView::comment_on_line);
        redraw(cx);
        let on_line = review.read_with(cx, ReviewView::composer_text);
        click("story-comment-1", cx);
        let back = review.read_with(cx, ReviewView::composer_text);

        assert_eq!(on_step, "");
        assert_eq!(on_line, "line draft");
        assert_eq!(back, "step draft");
    }

    #[gpui::test]
    fn the_step_box_takes_text_for_a_finding(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        story_step_open(&review, cx);
        let anchor = swarm_protocol::StepAnchor {
            step: Some("lookup-cell".to_owned()),
            title: "Look up the cell".to_owned(),
            code: Vec::new(),
            finding: Some("edge".to_owned()),
        };

        review.update(cx, |review, cx| {
            review.open_step_composer(anchor, Some("From a finding".to_owned()), cx);
        });
        redraw(cx);

        assert_eq!(
            review.read_with(cx, ReviewView::composer_text),
            "From a finding"
        );
        assert!(review.read_with(cx, |review, _| review.story_has_box_row()));
    }

    #[gpui::test]
    fn a_second_raise_keeps_the_text_the_user_edited(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        story_step_open(&review, cx);
        let anchor = swarm_protocol::StepAnchor {
            step: Some("lookup-cell".to_owned()),
            title: "Look up the cell".to_owned(),
            code: Vec::new(),
            finding: Some("edge".to_owned()),
        };
        let raise = |review: &mut ReviewView, cx: &mut Context<ReviewView>| {
            review.open_step_composer(anchor.clone(), Some("From a finding".to_owned()), cx);
        };

        review.update(cx, raise);
        redraw(cx);
        cx.simulate_input(" and my edit");
        review.update(cx, raise);
        redraw(cx);

        assert_eq!(
            review.read_with(cx, ReviewView::composer_text),
            "From a finding and my edit"
        );
    }

    #[gpui::test]
    fn the_comment_controls_of_a_story_have_names_and_are_in_the_tab_order(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        story_step_open(&review, cx);
        click("story-comment-1", cx);
        cx.simulate_input("A note");
        let root = workspace.read_with(cx, Workspace::focus_handle);

        let stops = swarm_ui::test_support::tab_walk(cx, &root, "tab");
        let has = |name: &str| stops.iter().any(|stop| stop == name);

        assert!(has("Button Comment"), "{stops:?}");
        assert!(has("Button Add comment"), "{stops:?}");
        assert!(has("Button Cancel"), "{stops:?}");
        assert!(has("Button Mark as reviewed"), "{stops:?}");
        assert_named(&stops);
    }

    fn finding_button(name: &str, finding: usize) -> &'static str {
        Box::leak(format!("{name}-{finding}").into_boxed_str())
    }

    fn dismissed_of(workspace: &Entity<Workspace>, cx: &VisualTestContext) -> Vec<String> {
        workspace.read_with(cx, |workspace, _| {
            workspace.data.story_dismissed(TaskId(0)).to_vec()
        })
    }

    fn to_decide(review: &Entity<ReviewView>, cx: &VisualTestContext) -> Vec<usize> {
        review.read_with(cx, |review, _| review.story_to_decide())
    }

    /// Gives the sample story `count` more findings on the story itself.
    fn add_story_findings(workspace: &Entity<Workspace>, count: usize, cx: &mut VisualTestContext) {
        workspace.update(cx, |workspace, cx| {
            let id = workspace
                .data
                .diff_id(TaskId(0))
                .expect("the task has a diff");
            let mut view = (*workspace.data.story(TaskId(0)).expect("the sample story")).clone();
            let mut story: swarm_protocol::story::Story =
                serde_json::from_str(&view.json).expect("the story parses");

            for number in 0..count {
                story.findings.push(swarm_protocol::story::Finding {
                    id: format!("extra-{number}"),
                    title: format!("Extra finding {number}"),
                    body: "A body.".to_owned(),
                    step: None,
                    code: Vec::new(),
                });
            }
            view.json = serde_json::to_string(&story).expect("the story serializes");
            view.marks = workspace.data.story_marks(TaskId(0)).to_vec();
            view.dismissed = workspace.data.story_dismissed(TaskId(0)).to_vec();

            workspace.data.store_story(id, Some(view), &[]);
            cx.notify();
        });
        redraw(cx);
    }

    #[gpui::test]
    fn a_step_with_findings_says_so_in_its_row_label(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        story_flow(&review, cx);

        let with = review.update(cx, |review, cx| review.story_step_node(1, cx).1);
        let without = review.update(cx, |review, cx| review.story_step_node(0, cx).1);

        assert!(with.is_some_and(|label| label.contains(", 1 finding")));
        assert!(without.is_some_and(|label| !label.contains("finding")));
    }

    #[gpui::test]
    fn the_open_step_shows_its_finding_with_both_buttons(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        story_step_open(&review, cx);

        assert!(cx.debug_bounds("story-finding-0").is_some());
        assert!(
            cx.debug_bounds(finding_button("story-finding-raise", 0))
                .is_some()
        );
        assert!(
            cx.debug_bounds(finding_button("story-finding-dismiss", 0))
                .is_some()
        );
    }

    #[gpui::test]
    fn a_raised_finding_shows_its_card_without_buttons(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        story_flow(&review, cx);
        cx.simulate_resize(gpui::size(px(1400.), px(3000.)));
        cx.simulate_keystrokes("j j j o");
        redraw(cx);

        assert!(cx.debug_bounds("story-finding-2").is_some());
        assert!(
            cx.debug_bounds(finding_button("story-finding-raise", 2))
                .is_none()
        );
        assert!(
            cx.debug_bounds(finding_button("story-finding-dismiss", 2))
                .is_none()
        );
    }

    #[gpui::test]
    fn a_dismissed_finding_folds_to_one_row_with_raise_it_and_show(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        story_flow(&review, cx);
        cx.simulate_resize(gpui::size(px(1400.), px(3000.)));
        cx.simulate_keystrokes("j j o");
        redraw(cx);

        let row = cx
            .debug_bounds("story-finding-1")
            .map(|bounds| bounds.size.height);

        assert_eq!(row, Some(px(36.)));
        assert!(
            cx.debug_bounds(finding_button("story-finding-raise", 1))
                .is_some()
        );
        assert!(
            cx.debug_bounds(finding_button("story-finding-show", 1))
                .is_some()
        );
        assert!(
            cx.debug_bounds(finding_button("story-finding-dismiss", 1))
                .is_none()
        );
    }

    #[gpui::test]
    fn show_unfolds_a_dismissed_finding_and_undo_clears_the_dismissal(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        story_flow(&review, cx);
        cx.simulate_resize(gpui::size(px(1400.), px(3000.)));
        cx.simulate_keystrokes("j j o");
        redraw(cx);

        click(finding_button("story-finding-show", 1), cx);
        let undo = cx
            .debug_bounds(finding_button("story-finding-undo", 1))
            .is_some();
        let raise = cx
            .debug_bounds(finding_button("story-finding-raise", 1))
            .is_some();
        click(finding_button("story-finding-undo", 1), cx);

        assert!(undo && raise);
        assert!(!dismissed_of(&workspace, cx).contains(&"cache-grows".to_owned()));
        assert!(
            cx.debug_bounds(finding_button("story-finding-dismiss", 1))
                .is_some()
        );
    }

    #[gpui::test]
    fn not_an_issue_folds_the_card_and_leaves_to_decide(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        story_step_open(&review, cx);
        let before = to_decide(&review, cx);

        click(finding_button("story-finding-dismiss", 0), cx);

        assert_eq!(before, [0, 3]);
        assert_eq!(to_decide(&review, cx), [3]);
        assert!(
            cx.debug_bounds(finding_button("story-finding-show", 0))
                .is_some()
        );
        assert!(dismissed_of(&workspace, cx).contains(&"edge-read".to_owned()));
    }

    #[gpui::test]
    fn raise_it_opens_the_box_with_the_text_and_the_finding_and_adding_raises_it(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        story_step_open(&review, cx);

        click(finding_button("story-finding-raise", 0), cx);
        let anchor = review.read_with(cx, |review, _| review.composer_anchor());
        let text = review.read_with(cx, ReviewView::composer_text);
        click("comment-submit", cx);
        cx.run_until_parked();
        redraw(cx);
        let made = newest_comment(&workspace, cx);

        assert!(
            matches!(
                &anchor,
                Some(CommentAnchor::Step(step))
                    if step.step.as_deref() == Some("lookup-cell")
                        && step.finding.as_deref() == Some("edge-read")
                        && !step.code.is_empty()
            ),
            "{anchor:?}"
        );
        assert!(text.starts_with("A cell past the edge reads one column too far\n\n"));
        assert_eq!(made.state, swarm_protocol::CommentState::Pending);
        assert_eq!(to_decide(&review, cx), [3]);
        assert!(
            cx.debug_bounds(finding_button("story-finding-raise", 0))
                .is_none()
        );
    }

    #[gpui::test]
    fn deleting_the_raised_comment_returns_the_finding_to_decide(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        story_step_open(&review, cx);
        click(finding_button("story-finding-raise", 0), cx);
        click("comment-submit", cx);
        cx.run_until_parked();
        redraw(cx);
        let made = newest_comment(&workspace, cx);

        workspace.update(cx, |workspace, cx| {
            workspace.comment_event(
                &CommentEvent::Deleted {
                    task: swarm_protocol::TaskId(0),
                    id: made.id,
                },
                cx,
            );
        });
        redraw(cx);

        assert_eq!(to_decide(&review, cx), [0, 3]);
        assert!(
            cx.debug_bounds(finding_button("story-finding-raise", 0))
                .is_some()
        );
    }

    #[gpui::test]
    fn to_decide_lists_the_findings_and_a_step_row_opens_its_step(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);

        let rows = (cx.debug_bounds("story-decide-0").is_some())
            && cx.debug_bounds("story-decide-1").is_some()
            && cx.debug_bounds("story-decide-more").is_none();
        click("story-decide-0", cx);

        assert!(rows);
        assert_eq!(
            story_at(&review, cx),
            Some((Mode::Story, Page::Flow(0), 1, Some(1)))
        );
        assert!(cx.debug_bounds("story-finding-0").is_some());
    }

    #[gpui::test]
    fn a_story_row_opens_in_place_and_raise_it_opens_the_story_box(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);

        click("story-decide-1", cx);
        let open = review.read_with(cx, |review, _| review.story_open_finding());
        let buttons = cx.debug_bounds("story-decide-raise").is_some()
            && cx.debug_bounds("story-decide-dismiss").is_some();
        click("story-decide-raise", cx);
        let anchor = review.read_with(cx, |review, _| review.composer_anchor());
        let text = review.read_with(cx, ReviewView::composer_text);

        assert_eq!(open, Some(3));
        assert!(buttons);
        assert!(
            matches!(
                &anchor,
                Some(CommentAnchor::Step(step))
                    if step.step.is_none() && step.finding.as_deref() == Some("resize-test")
            ),
            "{anchor:?}"
        );
        assert!(text.starts_with("No test resizes the grid to a smaller size"));
    }

    #[gpui::test]
    fn only_one_story_row_is_open_at_a_time(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        add_story_findings(&workspace, 2, cx);
        cx.simulate_resize(gpui::size(px(1400.), px(3000.)));

        click("story-decide-1", cx);
        click("story-decide-2", cx);

        assert_eq!(
            review.read_with(cx, |review, _| review.story_open_finding()),
            Some(4)
        );
    }

    #[gpui::test]
    fn to_decide_shows_five_rows_then_show_more_shows_all(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        add_story_findings(&workspace, 6, cx);

        let fifth = cx.debug_bounds("story-decide-4").is_some();
        let sixth = cx.debug_bounds("story-decide-5").is_some();
        let more = cx
            .debug_bounds("story-decide-more")
            .map(|bounds| bounds.size.height);
        click("story-decide-more", cx);

        assert!(fifth && !sixth);
        assert_eq!(more, Some(px(36.)));
        assert!(cx.debug_bounds("story-decide-7").is_some());
        assert!(cx.debug_bounds("story-decide-more").is_none());
        assert_eq!(to_decide(&review, cx).len(), 8);
    }

    #[gpui::test]
    fn the_findings_row_cycles_through_the_findings_to_decide(cx: &mut TestAppContext) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);

        click("story-findings-row", cx);
        let first = story_at(&review, cx);
        click("story-findings-row", cx);
        let second = story_at(&review, cx);
        let story_row = review.read_with(cx, |review, _| review.story_open_finding());
        click("story-findings-row", cx);
        let third = story_at(&review, cx);

        assert_eq!(first, Some((Mode::Story, Page::Flow(0), 1, Some(1))));
        assert_eq!(second.map(|at| at.1), Some(Page::Overview));
        assert_eq!(story_row, Some(3));
        assert_eq!(third, Some((Mode::Story, Page::Flow(0), 1, Some(1))));
    }

    #[gpui::test]
    fn the_findings_row_is_labelled_with_the_count_and_the_finding_cards_are_groups(
        cx: &mut TestAppContext,
    ) {
        let (workspace, cx) = setup(cx);
        let review = story_open(&workspace, cx);
        story_step_open(&review, cx);
        let root = workspace.read_with(cx, Workspace::focus_handle);

        let stops = swarm_ui::test_support::tab_walk(cx, &root, "tab");
        let has = |name: &str| stops.iter().any(|stop| stop == name);

        assert!(has("Button Findings, 2 to decide"), "{stops:?}");
        assert!(
            has("Button Raise it, A cell past the edge reads one column too far"),
            "{stops:?}"
        );
        assert!(
            has("Button Not an issue, A cell past the edge reads one column too far"),
            "{stops:?}"
        );
        assert_named(&stops);
    }

    #[gpui::test]
    fn a_dismissal_goes_to_the_daemon_and_the_last_toggle_wins(cx: &mut TestAppContext) {
        let (workspace, cx, _reads, sent) = story_workspace(ReviewSource::Merged, unmarked, cx);
        wait_for_story(&workspace, cx);

        workspace.update(cx, |workspace, cx| {
            workspace.set_finding_dismissed(TaskId(0), "edge-read".to_owned(), true, cx);
            workspace.set_finding_dismissed(TaskId(0), "edge-read".to_owned(), false, cx);
        });
        let on_screen = dismissed_of(&workspace, cx);
        crate::daemon::tests::wait_until(cx, |cx| {
            redraw(cx);
            sent.len() >= 2
        });
        let seen: Vec<_> = sent.try_iter().collect();

        assert_eq!(on_screen, ["cache-grows"]);
        assert_eq!(seen.first(), Some(&("edge-read".to_owned(), true)));
        assert_eq!(seen.last(), Some(&("edge-read".to_owned(), false)));
    }

    #[gpui::test]
    fn a_dismissal_without_a_connected_daemon_changes_nothing(cx: &mut TestAppContext) {
        let (workspace, cx, _reads, sent) = story_workspace(ReviewSource::Merged, unmarked, cx);
        wait_for_story(&workspace, cx);

        workspace.update(cx, |workspace, cx| {
            workspace.daemon = None;
            workspace.set_finding_dismissed(TaskId(0), "edge-read".to_owned(), true, cx);
        });

        assert_eq!(dismissed_of(&workspace, cx), ["cache-grows"]);
        assert!(sent.is_empty());
    }
}
