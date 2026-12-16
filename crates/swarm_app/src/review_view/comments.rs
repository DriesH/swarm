//! Comments in the Review view: the line cursor, the comment box and the threads.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui::{
    AnyElement, Context, Entity, FocusHandle, Focusable as _, FontWeight, Role, SharedString,
    Subscription, div, px,
};
use swarm_protocol::{
    COMMENT_BYTES, CommentAnchor, CommentId, CommentState, DiffLineKind, DiffSide, LineAnchor,
    NewComment, ReviewComment, ReviewSource, StepAnchor,
};
use swarm_ui::prelude::*;
use swarm_ui::{TextArea, ThemeColors};

use super::{
    AgentLabel, DiffStyle, FileKey, NUMBER_WIDTH, ReviewView, SIGN_WIDTH, hunk_line,
    update_workspace,
};
use crate::actions::{COMPOSER_CONTEXT, CancelReply, REPLY_CONTEXT};
use crate::markdown;
use crate::model::TaskId;
use crate::panels::error_alert;
use crate::review_comments::CommentSlot;
use crate::review_model::{
    ComposerAt, LinePos, Place, Row, ago, anchor_for, find_line, first_changed_line, place_threads,
    refind_line, side_of,
};

const TOO_LONG: &str = "Comment is too long";
const FIRST_WORDS: usize = 8;

/// ⌥← and ⌥→ pick the side of the split view the cursor stands on.
pub(super) fn side_of_key(keystroke: &gpui::Keystroke) -> Option<DiffSide> {
    let modifiers = keystroke.modifiers;
    if !modifiers.alt || modifiers.shift || modifiers.control || modifiers.platform {
        return None;
    }

    match keystroke.key.as_str() {
        "left" => Some(DiffSide::Old),
        "right" => Some(DiffSide::New),
        _ => None,
    }
}

/// How often the relative times of delivered comments are drawn again.
const CLOCK_TICK: Duration = Duration::from_secs(5);

/// The line cursor: a line of a file, kept by the file's key so it survives a new diff
/// that leaves the file as it was.
pub(super) struct Cursor {
    pub key: FileKey,
    pub digest: u64,
    pub pos: LinePos,
}

/// Where an unsent comment was left: a line, or a step or the story with the finding it
/// raises.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum DraftKey {
    Line(TaskId, ReviewSource, FileKey, DiffSide, u32),
    Step(TaskId, Option<String>, Option<String>),
}

impl DraftKey {
    fn task(&self) -> TaskId {
        match self {
            Self::Line(task, ..) | Self::Step(task, ..) => *task,
        }
    }
}

/// Tells one comment box from another, even when its line moves.
type BoxId = u64;

/// The line, step or story a comment box is open on.
struct Open {
    id: BoxId,
    task: TaskId,
    source: ReviewSource,
    anchor: CommentAnchor,
    daemon_task: swarm_protocol::TaskId,
    error: Option<SharedString>,
}

/// Where a comment is, for its header: its line, "step" or "story".
fn place_label(anchor: &CommentAnchor) -> String {
    match anchor {
        CommentAnchor::Line(line) => format!("line {}", line.line),
        CommentAnchor::Step(step) if step.step.is_some() => "step".to_owned(),
        CommentAnchor::Step(_) => "story".to_owned(),
    }
}

/// Where a comment is, for a screen reader: the file and line, the step by its title, or
/// the story.
fn place_words(anchor: &CommentAnchor, file: &str) -> String {
    match anchor {
        CommentAnchor::Line(line) => format!("{file} line {}", line.line),
        CommentAnchor::Step(step) if step.step.is_some() => format!("step {}", step.title),
        CommentAnchor::Step(_) => "the story".to_owned(),
    }
}

impl Open {
    fn line(&self) -> Option<&LineAnchor> {
        self.anchor.line()
    }

    fn line_mut(&mut self) -> Option<&mut LineAnchor> {
        match &mut self.anchor {
            CommentAnchor::Line(line) => Some(line),
            CommentAnchor::Step(_) => None,
        }
    }

    /// The file of a line box.
    fn key(&self) -> Option<FileKey> {
        self.line()
            .map(|line| (line.worktree.clone(), line.path.clone()))
    }

    fn draft_key(&self) -> DraftKey {
        match &self.anchor {
            CommentAnchor::Line(line) => DraftKey::Line(
                self.task,
                self.source,
                (line.worktree.clone(), line.path.clone()),
                line.side,
                line.line,
            ),
            CommentAnchor::Step(step) => {
                DraftKey::Step(self.task, step.step.clone(), step.finding.clone())
            }
        }
    }
}

/// What a box left behind on its line.
struct Draft {
    id: BoxId,
    text: String,
    error: Option<SharedString>,
}

/// The one comment box, and the unsent text of lines it left.
pub(super) struct Composer {
    pub input: Entity<TextArea>,
    open: Option<Open>,
    drafts: HashMap<DraftKey, Draft>,
    /// Boxes whose comment is on its way to the daemon.
    sending: HashSet<BoxId>,
    next_id: BoxId,
    _subscription: Subscription,
}

impl Composer {
    pub(super) fn new(cx: &mut Context<ReviewView>) -> Self {
        let input = cx.new(|cx| {
            let mut area = TextArea::new(cx);
            area.set_label("Comment", cx);
            area.set_rows(3, cx);
            area
        });
        let subscription = cx.subscribe(&input, |this, _, event, cx| match event {
            TextInputEvent::Changed(_) => cx.notify(),
            TextInputEvent::Submitted(_) => this.submit_composer(cx),
        });

        Self {
            input,
            open: None,
            drafts: HashMap::new(),
            sending: HashSet::new(),
            next_id: 1,
            _subscription: subscription,
        }
    }

    fn new_id(&mut self) -> BoxId {
        let id = self.next_id;

        self.next_id += 1;

        id
    }

    fn is_sending(&self) -> bool {
        self.open
            .as_ref()
            .is_some_and(|open| self.sending.contains(&open.id))
    }

    #[cfg(test)]
    pub(super) fn is_open(&self) -> bool {
        self.open.is_some()
    }
}

/// The reply field of a thread.
pub(super) struct ReplyBox {
    input: Entity<TextArea>,
    /// The field shows under the thread.
    open: bool,
    /// The reply is on its way to the daemon.
    sending: bool,
    /// The last reply went through, and the field has not opened since.
    sent: bool,
    /// The Reply button, which gets focus back when the field closes.
    button: FocusHandle,
    /// The Send and Cancel buttons. Both are off while the reply is on its way, but
    /// focus stays on the one the user used.
    send: FocusHandle,
    cancel: FocusHandle,
    /// The Delete, Resolve or Reopen button.
    action: FocusHandle,
    /// The folded card, which stands in for a thread that folds.
    folded: FocusHandle,
    _subscription: Subscription,
}

/// Where focus goes at the next frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReplyFocus {
    Field(CommentId),
    Button(CommentId),
    /// The Reply button, unless focus has left the field since the reply was sent.
    ButtonFromField(CommentId),
}

/// A thread's Reply button. It only opens the field, which has its own Cancel, so it
/// is not a toggle.
pub(super) fn reply_open_button(
    id: CommentId,
    focus: &FocusHandle,
    view: &Entity<ReviewView>,
) -> Button {
    let numeric = usize::try_from(id.0).unwrap_or(usize::MAX);
    let view = view.clone();

    Button::new(("comment-reply-open", numeric), "Reply")
        .variant(ButtonVariant::Ghost)
        .debug_selector(|| format!("comment-reply-open-{numeric}"))
        .track_focus(focus)
        .on_click(move |_, _, cx| {
            view.update(cx, |this, cx| this.open_reply(id, cx));
        })
}

fn system_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

/// The first few words of a comment, for a folded thread.
pub(crate) fn first_words(body: &str) -> String {
    let words: Vec<&str> = body.split_whitespace().take(FIRST_WORDS + 1).collect();

    if words.len() > FIRST_WORDS {
        format!("{}\u{2026}", words[..FIRST_WORDS].join(" "))
    } else {
        words.join(" ")
    }
}

/// "Add comment" on Merged, where it waits; "Comment" on Live, where it goes at once.
pub(crate) fn submit_label(source: ReviewSource) -> &'static str {
    match source {
        ReviewSource::Merged => "Add comment",
        ReviewSource::Live => "Comment",
    }
}

/// "→ orchestrator", then the worker once the comment went to one.
fn route_text(comment: &ReviewComment, agents: &[AgentLabel]) -> String {
    let worker = comment
        .to
        .and_then(|id| agents.iter().find(|agent| agent.id == id));

    match worker {
        Some(agent) => format!("\u{2192} orchestrator \u{2192} {}", agent.name),
        None => "\u{2192} orchestrator".to_owned(),
    }
}

/// The state of a comment for a screen reader.
fn state_word(comment: &ReviewComment) -> &'static str {
    match (comment.state, comment.delivered_at) {
        (CommentState::Pending, _) => "Pending",
        (CommentState::Sent, None) => "In flight",
        (CommentState::Sent, Some(_)) => "Delivered",
        (CommentState::Resolved, _) => "Resolved",
    }
}

/// The text and tone of a comment's state tag: Pending until Request changes, In flight
/// until the orchestrator's terminal got it, then Delivered with its age.
pub(super) fn state_label(comment: &ReviewComment, now: u64) -> (String, TagTone) {
    match (comment.state, comment.delivered_at) {
        (CommentState::Pending, _) => ("Pending".to_owned(), TagTone::Warn),
        (CommentState::Sent, None) => ("In flight".to_owned(), TagTone::Accent),
        (CommentState::Sent, Some(delivered)) => {
            let when = ago(delivered, now);
            let text = if when == "now" {
                "Delivered now".to_owned()
            } else {
                format!("Delivered {when} ago")
            };

            (text, TagTone::Ok)
        }
        (CommentState::Resolved, _) => ("Resolved".to_owned(), TagTone::Neutral),
    }
}

/// What a screen reader says about a reply: it is on its way, or it went through.
pub(super) fn reply_status(thread: usize, sending: bool, sent: bool) -> Option<LiveRegion> {
    let text = if sending {
        "Sending reply"
    } else if sent {
        "Reply sent"
    } else {
        return None;
    };

    Some(LiveRegion::status(("comment-reply-status", thread), text))
}

fn state_tag(comment: &ReviewComment, now: u64) -> Tag {
    let (text, tone) = state_label(comment, now);

    Tag::new(text).tone(tone)
}

impl ReviewView {
    /// Works out where the comments of the task show, after the files or the comments
    /// changed.
    pub(super) fn place_comments(&mut self) {
        let Some(input) = self.input.clone() else {
            return;
        };
        let Some(diff) = input.diff.as_ref() else {
            self.threads = Rc::from([]);
            self.open_counts = Rc::from([]);
            return;
        };
        let comments = Rc::clone(&input.comments);
        let threads = place_threads(diff, &comments, &input.loads);

        let mut counts = vec![0_u32; diff.files.len()];
        for thread in &threads {
            let open = comments
                .get(thread.root)
                .is_some_and(|root| root.state != CommentState::Resolved);

            if let (true, Some(count)) = (open, counts.get_mut(thread.file)) {
                *count += 1;
            }
        }

        let mut replies: HashMap<CommentId, Vec<usize>> = HashMap::new();
        for (index, comment) in comments.iter().enumerate() {
            if let Some(parent) = comment.parent {
                replies.entry(parent).or_default().push(index);
            }
        }

        self.parsed
            .retain(|id, _| comments.iter().any(|comment| comment.id == *id));
        for comment in comments.iter() {
            self.parsed
                .entry(comment.id)
                .or_insert_with(|| Rc::new(markdown::parse(&comment.body)));
        }

        self.reply_boxes
            .retain(|id, _| comments.iter().any(|comment| comment.id == *id));
        self.card_errors
            .retain(|id, _| comments.iter().any(|comment| comment.id == *id));
        self.unfolded
            .retain(|id| comments.iter().any(|comment| comment.id == *id));

        self.threads = threads.into();
        self.open_counts = counts.into();
        self.replies_of = Rc::new(replies);
        self.resolve_cursor();
    }

    /// Runs a clock while a delivered comment shows its age, so "Delivered 12s ago" moves
    /// on. The sample has a fixed time and needs none.
    pub(super) fn sync_clock(&mut self, cx: &mut Context<Self>) {
        let ticking = self.input.as_ref().is_some_and(|input| {
            input.fixed_now.is_none()
                && input.comments.iter().any(|comment| {
                    comment.state == CommentState::Sent && comment.delivered_at.is_some()
                })
        });

        if !ticking {
            self.clock = None;
        } else if self.clock.is_none() {
            self.clock = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(CLOCK_TICK).await;

                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        return;
                    }
                }
            }));
        }
    }

    /// Keeps the cursor on its line when the file is as it was, else drops it.
    fn resolve_cursor(&mut self) {
        let Some(cursor) = self.cursor.take() else {
            return;
        };
        let found = self
            .infos
            .iter()
            .position(|info| info.key == cursor.key && info.digest == cursor.digest);

        self.cursor = found.map(|file| Cursor {
            pos: LinePos {
                file: u32::try_from(file).unwrap_or(u32::MAX),
                ..cursor.pos
            },
            ..cursor
        });
    }

    #[cfg(test)]
    pub(crate) fn cursor_pos(&self) -> Option<LinePos> {
        self.cursor.as_ref().map(|cursor| cursor.pos)
    }

    #[cfg(test)]
    pub(crate) fn composer_is_open(&self) -> bool {
        self.composer.is_open()
    }

    #[cfg(test)]
    pub(crate) fn composer_text(&self, cx: &App) -> SharedString {
        self.composer.input.read(cx).text()
    }

    #[cfg(test)]
    pub(crate) fn composer_input(&self) -> &Entity<TextArea> {
        &self.composer.input
    }

    #[cfg(test)]
    pub(crate) fn composer_error(&self) -> Option<SharedString> {
        self.composer.open.as_ref()?.error.clone()
    }

    #[cfg(test)]
    pub(crate) fn thread_places(&self) -> Vec<(usize, Place, DiffSide)> {
        self.threads
            .iter()
            .map(|thread| (thread.root, thread.place, thread.side))
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn reply_for_test(&mut self, text: &str, root: CommentId, cx: &mut Context<Self>) {
        let input = self.reply_input(root, cx);

        input.update(cx, |input, cx| input.set_text(text.to_owned(), cx));
        self.submit_reply(root, cx);
    }

    /// Opens a thread on screen for a snapshot: its file selected, the thread unfolded
    /// and, with `reply`, its reply field open with that text.
    #[cfg(feature = "snapshot")]
    pub(crate) fn show_thread(
        &mut self,
        id: CommentId,
        reply: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        if let Some(file) = self.file_of_thread(id) {
            self.select_file(file, cx);
        }
        self.unfolded.insert(id);

        if let Some(text) = reply {
            let input = self.reply_input(id, cx);

            input.update(cx, |input, cx| input.set_text(text.to_owned(), cx));
            self.open_reply(id, cx);
        }

        self.after_card_change();
        cx.notify();
    }

    #[cfg(any(test, feature = "snapshot"))]
    pub(crate) fn file_of_thread(&self, id: CommentId) -> Option<usize> {
        let comments = &self.input.as_ref()?.comments;

        self.threads
            .iter()
            .find(|thread| comments.get(thread.root).is_some_and(|root| root.id == id))
            .map(|thread| thread.file)
    }

    #[cfg(test)]
    pub(crate) fn state_text_for_test(&self, id: CommentId) -> Option<String> {
        let input = self.input.as_ref()?;
        let comment = input.comments.iter().find(|comment| comment.id == id)?;

        Some(state_label(comment, input.fixed_now.unwrap_or_else(system_now)).0)
    }

    #[cfg(test)]
    pub(crate) fn reply_is_open(&self, root: CommentId) -> bool {
        self.reply_boxes.get(&root).is_some_and(|reply| reply.open)
    }

    #[cfg(test)]
    pub(crate) fn reply_sent(&self, root: CommentId) -> bool {
        self.reply_boxes.get(&root).is_some_and(|reply| reply.sent)
    }

    #[cfg(test)]
    pub(crate) fn reply_button_focus(
        &mut self,
        root: CommentId,
        cx: &mut Context<Self>,
    ) -> FocusHandle {
        self.reply_box(root, cx).button.clone()
    }

    #[cfg(test)]
    pub(crate) fn folded_focus(&mut self, root: CommentId, cx: &mut Context<Self>) -> FocusHandle {
        self.reply_box(root, cx).folded.clone()
    }

    #[cfg(test)]
    pub(crate) fn reply_sending(&self, root: CommentId) -> bool {
        self.reply_boxes
            .get(&root)
            .is_some_and(|reply| reply.sending)
    }

    #[cfg(test)]
    pub(crate) fn reply_input_for_test(
        &mut self,
        root: CommentId,
        cx: &mut Context<Self>,
    ) -> Entity<TextArea> {
        self.reply_input(root, cx)
    }

    #[cfg(test)]
    pub(crate) fn card_error(&self, id: CommentId) -> Option<SharedString> {
        self.card_errors.get(&id).cloned()
    }

    #[cfg(test)]
    pub(crate) fn composer_sending(&self) -> bool {
        self.composer.is_sending()
    }

    #[cfg(test)]
    pub(crate) fn composer_anchor(&self) -> Option<CommentAnchor> {
        self.composer.open.as_ref().map(|open| open.anchor.clone())
    }

    #[cfg(test)]
    pub(crate) fn composer_line(&self) -> Option<u32> {
        self.composer.open.as_ref()?.line().map(|line| line.line)
    }

    #[cfg(test)]
    pub(crate) fn draft_text(&self, pos: LinePos) -> Option<String> {
        let input = self.input.as_ref()?;
        let file = input.diff.as_ref()?.files.get(pos.file as usize)?;
        let anchor = anchor_for(file, pos.hunk as usize, pos.line as usize, pos.side)?;
        let key = DraftKey::Line(
            input.task,
            input.source,
            (file.worktree.clone(), file.path.clone()),
            anchor.side,
            anchor.line,
        );

        self.composer
            .drafts
            .get(&key)
            .map(|draft| draft.text.clone())
    }

    #[cfg(test)]
    pub(crate) fn submit_composer_for_test(&mut self, cx: &mut Context<Self>) {
        self.submit_composer(cx);
    }

    pub(crate) fn is_folded(&self, id: CommentId) -> bool {
        self.input.as_ref().is_some_and(|input| {
            input
                .comments
                .iter()
                .any(|comment| comment.id == id && comment.state == CommentState::Resolved)
        }) && !self.unfolded.contains(&id)
    }

    #[cfg(test)]
    pub(crate) fn open_count(&self, file: usize) -> u32 {
        self.open_counts.get(file).copied().unwrap_or(0)
    }

    /// Where the box is open on Merged, which is where the story shows it.
    pub(super) fn open_anchor(&self) -> Option<&CommentAnchor> {
        let open = self.composer.open.as_ref()?;
        let input = self.input.as_ref()?;

        (open.task == input.task && open.source == ReviewSource::Merged).then_some(&open.anchor)
    }

    /// Where the open comment box sits in the current diff: under its line, else at the
    /// top of its file card. `None` when its file is not in the diff.
    pub(super) fn composer_at(&self) -> Option<ComposerAt> {
        let open = self.composer.open.as_ref()?;
        let input = self.input.as_ref()?;
        let anchor = open.line()?;

        if open.task != input.task || open.source != input.source {
            return None;
        }

        let diff = input.diff.as_ref()?;
        let key = open.key()?;
        let file = diff
            .files
            .iter()
            .position(|file| (file.worktree.clone(), file.path.clone()) == key)?;
        let data = diff.files.get(file)?;

        let under = find_line(data, anchor.side, anchor.line).filter(|(hunk, line)| {
            data.hunks
                .get(*hunk as usize)
                .and_then(|hunk| hunk.lines.get(*line as usize))
                .is_some_and(|found| found.text == anchor.text)
        });

        Some(match under {
            Some((hunk, line)) => ComposerAt::Line(LinePos {
                file: u32::try_from(file).unwrap_or(u32::MAX),
                hunk,
                line,
                side: anchor.side,
            }),
            None => ComposerAt::Top { file },
        })
    }

    /// Moves the open comment box to where its line is in a new diff, so it stays put
    /// under the same code. A line that is gone keeps its number: the box then shows at
    /// the top of the card.
    pub(super) fn follow_composer(&mut self) {
        let Some(input) = self.input.as_ref() else {
            return;
        };
        let Some(open) = self.composer.open.as_mut() else {
            return;
        };
        let Some(diff) = input.diff.as_ref() else {
            return;
        };

        if open.task != input.task || open.source != input.source {
            return;
        }
        let Some(key) = open.key() else {
            return;
        };

        let file = diff
            .files
            .iter()
            .find(|file| (file.worktree.clone(), file.path.clone()) == key);
        let line = file.and_then(|file| refind_line(file, open.line()?));

        if let (Some(number), Some(anchor)) = (line, open.line_mut()) {
            anchor.line = number;
        }
    }

    /// The commentable lines on screen, in order, as `(row, position)`.
    fn line_positions(&self) -> Vec<(usize, LinePos)> {
        let Some(diff) = self.diff() else {
            return Vec::new();
        };
        let mut found = Vec::new();

        for (index, row) in self.body.rows.iter().enumerate() {
            match *row {
                Row::Line {
                    file, hunk, line, ..
                } => {
                    let side =
                        hunk_line(diff, file, hunk, line).and_then(|data| side_of(data.kind));

                    if let Some(side) = side {
                        found.push((
                            index,
                            LinePos {
                                file,
                                hunk,
                                line,
                                side,
                            },
                        ));
                    }
                }
                Row::Pair {
                    file,
                    hunk,
                    left,
                    right,
                } => {
                    for (side, half) in [(DiffSide::Old, left), (DiffSide::New, right)] {
                        let Some(half) = half else {
                            continue;
                        };
                        let real = hunk_line(diff, file, hunk, half.line)
                            .is_some_and(|data| data.kind != DiffLineKind::NoNewline);

                        if real {
                            found.push((
                                index,
                                LinePos {
                                    file,
                                    hunk,
                                    line: half.line,
                                    side,
                                },
                            ));
                        }
                    }
                }
                _ => {}
            }
        }

        found
    }

    /// The first changed line of the selected file that shows.
    fn first_line_of_selection(&self) -> Option<LinePos> {
        let selected = self.selected_file()?;
        let file = self.diff()?.files.get(selected)?;
        let at = first_changed_line(file, selected)?;

        self.line_positions()
            .iter()
            .any(|(_, pos)| *pos == at)
            .then_some(at)
    }

    /// Puts the cursor on a line.
    pub(super) fn set_cursor(&mut self, pos: LinePos, cx: &mut Context<Self>) {
        let Some(info) = self.infos.get(pos.file as usize) else {
            return;
        };

        self.cursor = Some(Cursor {
            key: info.key.clone(),
            digest: info.digest,
            pos,
        });
        cx.notify();
    }

    /// Moves the cursor to the next or previous commentable line. Without a cursor it
    /// goes to the first changed line of the selected file.
    pub(super) fn move_cursor(&mut self, step: isize, cx: &mut Context<Self>) {
        if let Some(task) = self.task() {
            self.story.pick(task);
        }

        let all = self.line_positions();
        let current = self.cursor.as_ref().map(|cursor| cursor.pos);
        let side = current.map(|pos| pos.side);

        let candidates: Vec<(usize, LinePos)> = all
            .into_iter()
            .filter(|(_, pos)| {
                self.style == DiffStyle::Unified || side.is_none_or(|side| pos.side == side)
            })
            .collect();
        if candidates.is_empty() {
            return;
        }

        let at = current.and_then(|current| {
            candidates.iter().position(|(_, pos)| {
                pos.file == current.file && pos.hunk == current.hunk && pos.line == current.line
            })
        });

        let target = match at {
            Some(at) => candidates.get(at.saturating_add_signed(step).min(candidates.len() - 1)),
            None => self
                .first_line_of_selection()
                .and_then(|first| candidates.iter().find(|(_, pos)| *pos == first))
                .or_else(|| candidates.first()),
        };

        let Some((row, pos)) = target.copied() else {
            return;
        };

        self.set_cursor(pos, cx);
        self.reveal_row(row);
    }

    /// In split view, moves the cursor to the other side: the line next to it, else the
    /// closest one on that side.
    pub(super) fn switch_side(&mut self, side: DiffSide, cx: &mut Context<Self>) {
        let Some(current) = self.cursor.as_ref().map(|cursor| cursor.pos) else {
            return;
        };
        if self.style != DiffStyle::Split || current.side == side {
            return;
        }

        let all = self.line_positions();
        let Some(row) = all
            .iter()
            .find(|(_, pos)| *pos == current)
            .map(|(row, _)| *row)
        else {
            return;
        };

        let target = all
            .iter()
            .filter(|(_, pos)| pos.side == side && pos.file == current.file)
            .min_by_key(|(candidate, _)| candidate.abs_diff(row));

        if let Some((row, pos)) = target.copied() {
            self.set_cursor(pos, cx);
            self.reveal_row(row);
        }
    }

    /// Opens the comment box on the cursor, else on the first changed line of the
    /// selected file.
    pub(crate) fn comment_on_line(&mut self, cx: &mut Context<Self>) {
        if self.story_shows() {
            self.story_comment_on_line(cx);
            return;
        }

        let pos = self
            .cursor
            .as_ref()
            .map(|cursor| cursor.pos)
            .or_else(|| self.first_line_of_selection());

        if let Some(pos) = pos {
            self.open_composer(pos, cx);
        }
    }

    /// Opens the comment box under a line. A draft left on that line comes back; the
    /// text of the box it replaces is kept as a draft of its own line.
    pub(crate) fn open_composer(&mut self, pos: LinePos, cx: &mut Context<Self>) {
        let Some(input) = self.input.clone() else {
            return;
        };
        let Some(diff) = input.diff.as_ref() else {
            return;
        };
        let Some(file) = diff.files.get(pos.file as usize) else {
            return;
        };
        let Some(anchor) = anchor_for(file, pos.hunk as usize, pos.line as usize, pos.side) else {
            return;
        };

        self.open_box(CommentAnchor::Line(anchor), None, cx);
        self.set_cursor(pos, cx);
    }

    /// Opens the comment box on a step of the story, or on the story itself when the anchor
    /// has no step. A draft left there comes back, unless `text` fills the field.
    pub(crate) fn open_step_composer(
        &mut self,
        anchor: StepAnchor,
        text: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.open_box(CommentAnchor::Step(anchor), text, cx);
    }

    /// Opens the one comment box on an anchor. The text of the box it replaces is kept as
    /// a draft of its own place.
    pub(super) fn open_box(
        &mut self,
        anchor: CommentAnchor,
        text: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(input) = self.input.clone() else {
            return;
        };
        let Some(diff) = input.diff.as_ref() else {
            return;
        };

        self.park_draft(cx);

        let source = match anchor {
            CommentAnchor::Line(_) => input.source,
            CommentAnchor::Step(_) => ReviewSource::Merged,
        };
        let mut open = Open {
            id: 0,
            task: input.task,
            source,
            anchor,
            daemon_task: diff.task,
            error: None,
        };
        let draft = self.composer.drafts.remove(&open.draft_key());

        open.id = draft
            .as_ref()
            .map_or_else(|| self.composer.new_id(), |draft| draft.id);
        open.error = draft.as_ref().and_then(|draft| draft.error.clone());

        let text = draft.map(|draft| draft.text).or(text).unwrap_or_default();

        self.composer
            .input
            .update(cx, |area, cx| area.set_text(text, cx));
        self.composer.open = Some(open);
        self.focus_composer = true;

        self.after_card_change();
        let composer_row = self
            .body
            .rows
            .iter()
            .position(|row| matches!(row, Row::Composer { .. }));
        if let Some(row) = composer_row {
            self.reveal_row(row);
        }
        self.story_reveal_composer();

        cx.notify();
    }

    /// Keeps the open box as the draft of its line. A box whose comment is on its way
    /// is kept too, so its answer finds it.
    fn park_draft(&mut self, cx: &Context<Self>) {
        let Some(open) = &self.composer.open else {
            return;
        };
        let text = self.composer.input.read(cx).text().to_string();
        let sending = self.composer.sending.contains(&open.id);

        if text.trim().is_empty() && !sending {
            self.composer.drafts.remove(&open.draft_key());
        } else {
            self.composer.drafts.insert(
                open.draft_key(),
                Draft {
                    id: open.id,
                    text,
                    error: open.error.clone(),
                },
            );
        }
    }

    /// Closes the comment box and drops its draft.
    pub(crate) fn cancel_composer(&mut self, cx: &mut Context<Self>) {
        let Some(open) = self.composer.open.take() else {
            return;
        };

        self.composer.drafts.remove(&open.draft_key());
        self.composer
            .input
            .update(cx, |area, cx| area.set_text("", cx));
        self.focus_body = true;

        self.after_card_change();
        cx.notify();
    }

    fn submit_composer(&mut self, cx: &mut Context<Self>) {
        let text = self.composer.input.read(cx).text();
        let body = text.trim().to_owned();
        let composer = &mut self.composer;
        let Some(open) = composer.open.as_mut() else {
            return;
        };

        if composer.sending.contains(&open.id) || body.is_empty() {
            return;
        }
        if body.len() > COMMENT_BYTES {
            open.error = Some(TOO_LONG.into());
            cx.notify();
            return;
        }

        open.error = None;
        let slot = CommentSlot::Composer(open.id);
        let comment = NewComment {
            task: open.daemon_task,
            parent: None,
            source: open.source,
            anchor: open.anchor.clone(),
            body,
        };
        composer.sending.insert(open.id);

        update_workspace(&self.workspace, cx, |workspace, cx| {
            workspace.add_review_comment(comment, slot, cx);
        });
        cx.notify();
    }

    /// What the daemon answered to an add, delete or resolve.
    pub(crate) fn comment_result(
        &mut self,
        slot: CommentSlot,
        result: Result<(), SharedString>,
        cx: &mut Context<Self>,
    ) {
        match slot {
            CommentSlot::Composer(id) => self.composer_answer(id, result, cx),
            CommentSlot::Reply(id) => self.reply_answer(id, result, cx),
            CommentSlot::Card(id) => match result {
                Ok(()) => {
                    self.card_errors.remove(&id);
                }
                Err(message) => {
                    self.card_errors.insert(id, message);
                }
            },
        }

        cx.notify();
    }

    /// Applies an answer to the box it was sent from, which may have left the screen.
    fn composer_answer(
        &mut self,
        id: BoxId,
        result: Result<(), SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.composer.sending.remove(&id);
        let shown = self
            .composer
            .open
            .as_ref()
            .is_some_and(|open| open.id == id);

        match result {
            Ok(()) if shown => {
                self.composer.open = None;
                self.composer
                    .input
                    .update(cx, |area, cx| area.set_text("", cx));
                self.focus_body = true;
                self.after_card_change();
            }
            Ok(()) => self.composer.drafts.retain(|_, draft| draft.id != id),
            Err(message) if shown => {
                if let Some(open) = self.composer.open.as_mut() {
                    open.error = Some(message);
                }
            }
            Err(message) => {
                if let Some(draft) = self
                    .composer
                    .drafts
                    .values_mut()
                    .find(|draft| draft.id == id)
                {
                    draft.error = Some(message);
                }
            }
        }
    }

    /// Applies an answer to a reply: on success the field clears and closes, and focus
    /// goes back to the Reply button if the field still holds it. On failure the field
    /// stays open with its text.
    fn reply_answer(
        &mut self,
        root: CommentId,
        result: Result<(), SharedString>,
        cx: &mut Context<Self>,
    ) {
        let sent = result.is_ok();

        if let Some(reply) = self.reply_boxes.get_mut(&root) {
            reply.sending = false;
            reply.sent = sent;
            reply.open = !sent;
            reply.input.update(cx, |input, cx| {
                input.set_disabled(false, cx);

                if sent {
                    input.set_text("", cx);
                }
            });
        }

        match result {
            Ok(()) => {
                self.card_errors.remove(&root);
                self.focus_reply = Some(ReplyFocus::ButtonFromField(root));
            }
            Err(message) => {
                self.card_errors.insert(root, message);
            }
        }

        self.after_card_change();
    }

    /// Forgets the draft and the box of a task that closed.
    pub(crate) fn forget_task_comments(&mut self, task: TaskId, cx: &mut Context<Self>) {
        self.composer.drafts.retain(|key, _| key.task() != task);

        if self
            .composer
            .open
            .as_ref()
            .is_some_and(|open| open.task == task)
        {
            self.composer.open = None;
            self.composer
                .input
                .update(cx, |area, cx| area.set_text("", cx));
        }
    }

    fn reply_box(&mut self, root: CommentId, cx: &mut Context<Self>) -> &mut ReplyBox {
        self.reply_boxes.entry(root).or_insert_with(|| {
            let input = cx.new(|cx| {
                let mut area = TextArea::new(cx);
                area.set_label("Reply", cx);
                area.set_rows(3, cx);
                area
            });
            let subscription = cx.subscribe(&input, move |this, _, event, cx| {
                if matches!(event, TextInputEvent::Submitted(_)) {
                    this.submit_reply(root, cx);
                }
            });

            ReplyBox {
                input,
                open: false,
                sending: false,
                sent: false,
                button: cx.focus_handle().tab_stop(true),
                send: cx.focus_handle().tab_stop(true),
                cancel: cx.focus_handle().tab_stop(true),
                action: cx.focus_handle().tab_stop(true),
                folded: cx.focus_handle().tab_stop(true),
                _subscription: subscription,
            }
        })
    }

    fn reply_input(&mut self, root: CommentId, cx: &mut Context<Self>) -> Entity<TextArea> {
        self.reply_box(root, cx).input.clone()
    }

    /// Shows the reply field of a thread and moves focus into it.
    pub(crate) fn open_reply(&mut self, root: CommentId, cx: &mut Context<Self>) {
        let reply = self.reply_box(root, cx);
        reply.open = true;
        reply.sent = false;
        self.focus_reply = Some(ReplyFocus::Field(root));

        self.after_card_change();
        cx.notify();
    }

    /// Closes the reply field, drops its text and gives focus back to the Reply button.
    /// A reply on its way keeps its field.
    pub(crate) fn cancel_reply(&mut self, root: CommentId, cx: &mut Context<Self>) {
        let Some(reply) = self.reply_boxes.get_mut(&root) else {
            return;
        };
        if reply.sending || !reply.open {
            return;
        }

        reply.open = false;
        reply.input.update(cx, |input, cx| input.set_text("", cx));
        self.card_errors.remove(&root);
        self.focus_reply = Some(ReplyFocus::Button(root));

        self.after_card_change();
        cx.notify();
    }

    /// Moves focus where the last reply action asked for.
    pub(super) fn apply_reply_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.focus_folded.filter(|id| self.is_folded(*id)) {
            let handle = self.reply_box(id, cx).folded.clone();

            self.focus_folded = None;
            window.focus(&handle, cx);
        }

        let Some(focus) = self.focus_reply.take() else {
            return;
        };

        match focus {
            ReplyFocus::Field(root) => {
                let handle = self.reply_input(root, cx).focus_handle(cx);

                window.focus(&handle, cx);
            }
            ReplyFocus::Button(root) => {
                let handle = self.reply_box(root, cx).button.clone();

                window.focus(&handle, cx);
            }
            ReplyFocus::ButtonFromField(root) => {
                let reply = self.reply_box(root, cx);
                let (field, button) = (reply.input.focus_handle(cx), reply.button.clone());
                let in_field = field.contains_focused(window, cx)
                    || reply.send.is_focused(window)
                    || reply.cancel.is_focused(window);

                if in_field {
                    window.focus(&button, cx);
                }
            }
        }
    }

    /// Moves focus off the controls of a thread that is about to go: to the next control
    /// after them, else the one before, else the diff.
    fn leave_thread(&self, id: CommentId, window: &mut Window, cx: &mut App) {
        let Some(reply) = self.reply_boxes.get(&id) else {
            window.focus(self.body_focus(), cx);
            return;
        };
        let own = [&reply.action, &reply.button, &reply.send, &reply.cancel];
        let owns = |window: &Window| own.iter().any(|handle| handle.is_focused(window));
        let settled = |window: &Window, cx: &App| {
            !owns(window) && self.body_focus().contains_focused(window, cx)
        };

        window.focus(&reply.cancel, cx);
        for _ in 0..own.len() {
            window.focus_next(cx);
            if settled(window, cx) {
                return;
            }
        }

        window.focus(&reply.action, cx);
        for _ in 0..own.len() {
            window.focus_prev(cx);
            if settled(window, cx) {
                return;
            }
        }

        window.focus(self.body_focus(), cx);
    }

    /// Sends the text of a thread's reply field as a reply.
    pub(crate) fn submit_reply(&mut self, root: CommentId, cx: &mut Context<Self>) {
        let Some(reply) = self.reply_boxes.get_mut(&root) else {
            return;
        };
        let body = reply.input.read(cx).text().trim().to_owned();
        let parent = self
            .input
            .as_ref()
            .and_then(|input| input.comments.iter().find(|comment| comment.id == root))
            .cloned();
        let Some(parent) = parent else {
            return;
        };

        if reply.sending || body.is_empty() {
            return;
        }
        if body.len() > COMMENT_BYTES {
            self.card_errors.insert(root, TOO_LONG.into());
            cx.notify();
            return;
        }

        self.card_errors.remove(&root);
        reply.sending = true;
        reply
            .input
            .update(cx, |input, cx| input.set_disabled(true, cx));

        let comment = NewComment {
            task: parent.task,
            parent: Some(parent.id),
            source: parent.source,
            anchor: parent.anchor,
            body,
        };

        update_workspace(&self.workspace, cx, |workspace, cx| {
            workspace.add_review_comment(comment, CommentSlot::Reply(root), cx);
        });
        cx.notify();
    }

    /// The indent of a comment row: under the gutter, and in the column of its side
    /// in Split.
    fn indented(&self, side: DiffSide, card: AnyElement) -> AnyElement {
        let gutter = NUMBER_WIDTH * 2. + SIGN_WIDTH;

        match self.style {
            DiffStyle::Unified => div()
                .w_full()
                .pl(px(gutter))
                .pr(px(12.))
                .py(px(6.))
                .child(card)
                .into_any_element(),
            DiffStyle::Split => {
                let column = div()
                    .w_1_2()
                    .min_w_0()
                    .pl(px(NUMBER_WIDTH + SIGN_WIDTH))
                    .pr(px(12.))
                    .py(px(6.))
                    .child(card);
                let empty = div().w_1_2();

                let row = div().flex().w_full();
                match side {
                    DiffSide::Old => row.child(column).child(empty),
                    DiffSide::New => row.child(empty).child(column),
                }
                .into_any_element()
            }
        }
    }

    pub(super) fn thread_row(
        &mut self,
        thread: usize,
        index: usize,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(placed) = self.threads.get(thread).copied() else {
            return div().into_any_element();
        };
        let name = self
            .infos
            .get(placed.file)
            .map_or_else(SharedString::default, |info| info.name.clone());
        let card = self.thread_card(
            placed.root,
            (&name, placed.place == Place::Top),
            index,
            colors,
            cx,
        );

        self.indented(placed.side, card)
    }

    /// A thread: its root comment, the replies and the buttons, or one row when it is
    /// resolved and folded. `root` is an index into the comments of the input; `name` is
    /// the file of a line comment, and `at_top` shows the line's text as a quote.
    pub(super) fn thread_card(
        &mut self,
        root: usize,
        (name, at_top): (&SharedString, bool),
        index: usize,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(input) = self.input.clone() else {
            return div().into_any_element();
        };
        let Some(root) = input.comments.get(root).cloned() else {
            return div().into_any_element();
        };
        let now = input.fixed_now.unwrap_or_else(system_now);
        let folded = root.state == CommentState::Resolved && !self.unfolded.contains(&root.id);

        if folded {
            let focus = self.reply_box(root.id, cx).folded.clone();

            Self::folded_thread(&root, &focus, name, index, colors, cx)
        } else {
            self.open_thread(&root, at_top, name, now, colors, cx)
        }
    }

    fn folded_thread(
        root: &ReviewComment,
        focus: &FocusHandle,
        name: &SharedString,
        index: usize,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = root.id;
        let view = cx.entity();
        let (line, raised, active, accent) =
            (colors.line, colors.raised, colors.active, colors.accent);

        h_flex()
            .id(("comment-folded", index))
            .debug_selector(|| format!("comment-folded-{}", root.id.0))
            .role(Role::Button)
            .aria_label(format!(
                "Resolved comment on {}: {}",
                place_words(&root.anchor, name),
                first_words(&root.body)
            ))
            .aria_expanded(false)
            .track_focus(focus)
            .cursor_pointer()
            .h(px(30.))
            .px(px(10.))
            .gap(px(8.))
            .rounded(px(8.))
            .border_1()
            .border_color(line)
            .bg(raised)
            .hover(move |style| style.bg(active))
            .focus_visible(move |style| swarm_ui::styles::focus_ring(style, accent))
            .on_click(move |_, _, cx| {
                view.update(cx, |this, cx| {
                    this.unfolded.insert(id);
                    this.after_card_change();
                    cx.notify();
                });
            })
            .child(
                Icon::new(IconName::ChevronRight)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(
                div().flex_1().min_w_0().flex().child(
                    Label::new(format!("Resolved \u{b7} {}", first_words(&root.body)))
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .truncate(),
                ),
            )
            .into_any_element()
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one flat element tree reads best in one place"
    )]
    fn open_thread(
        &mut self,
        root: &ReviewComment,
        at_top: bool,
        name: &SharedString,
        now: u64,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = root.id;
        let numeric = usize::try_from(id.0).unwrap_or(usize::MAX);
        let resolved = root.state == CommentState::Resolved;
        let view = cx.entity();
        let (reply_input, reply_open, reply_sending, reply_button, reply_sent) = {
            let reply = self.reply_box(id, cx);

            (
                reply.input.clone(),
                reply.open,
                reply.sending,
                reply.button.clone(),
                reply.sent,
            )
        };
        let (send_focus, cancel_focus, action_focus) = {
            let reply = self.reply_box(id, cx);

            (
                reply.send.clone(),
                reply.cancel.clone(),
                reply.action.clone(),
            )
        };
        let reply_empty = reply_input.read(cx).text().trim().is_empty();
        let replies: Vec<ReviewComment> = self
            .replies_of
            .get(&id)
            .into_iter()
            .flatten()
            .filter_map(|index| self.input.as_ref()?.comments.get(*index).cloned())
            .collect();
        let error = self.card_errors.get(&id).cloned();
        let input_agents = self
            .input
            .as_ref()
            .map_or_else(|| Rc::from([]), |input| Rc::clone(&input.agents));
        let (line, raised) = (colors.line, colors.raised);

        let header = h_flex()
            .gap(px(8.))
            .child(
                Label::new("You")
                    .size(LabelSize::Small)
                    .weight(FontWeight::SEMIBOLD),
            )
            .child(
                Label::new(place_label(&root.anchor))
                    .size(LabelSize::Small)
                    .color(Color::Faint),
            )
            .child(state_tag(root, now))
            .when(root.outdated, |header| {
                header.child(Tag::new("Outdated").tone(TagTone::Warn))
            })
            .child(div().flex_1())
            .child(
                div().min_w_0().flex().child(
                    Label::new(route_text(root, &input_agents))
                        .mono()
                        .size(LabelSize::XSmall)
                        .color(Color::Faint)
                        .truncate(),
                ),
            )
            .when(resolved, |header| {
                let fold_view = view.clone();

                header.child(
                    IconButton::new(
                        ("comment-fold", numeric),
                        IconName::ChevronDown,
                        "Fold thread",
                    )
                    .debug_selector(|| format!("comment-fold-{numeric}"))
                    .color(Color::Muted)
                    .on_click(move |_, _, cx| {
                        fold_view.update(cx, |this, cx| {
                            this.unfolded.remove(&id);
                            this.focus_folded = Some(id);
                            this.after_card_change();
                            cx.notify();
                        });
                    }),
                )
            });

        let quote = at_top.then(|| {
            div()
                .border_l_2()
                .border_color(line)
                .pl(px(8.))
                .min_w_0()
                .flex()
                .child(
                    Label::new(super::display_text(
                        root.anchor.line().map_or("", |anchor| anchor.text.as_str()),
                    ))
                    .mono()
                    .size(LabelSize::XSmall)
                    .color(Color::Faint)
                    .truncate(),
                )
        });

        let body = |comment: &ReviewComment| {
            self.parsed.get(&comment.id).map(|parsed| {
                div()
                    .id((
                        "comment-body",
                        usize::try_from(comment.id.0).unwrap_or(usize::MAX),
                    ))
                    .child(markdown::render(parsed, false, colors))
            })
        };

        let reply_rows: Vec<AnyElement> = replies
            .iter()
            .map(|reply| {
                v_flex()
                    .gap(px(4.))
                    .pt(px(8.))
                    .border_t_1()
                    .border_color(line)
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .child(
                                Label::new("You")
                                    .size(LabelSize::Small)
                                    .weight(FontWeight::SEMIBOLD),
                            )
                            .child(state_tag(reply, now)),
                    )
                    .children(body(reply))
                    .into_any_element()
            })
            .collect();

        let workspace = self.workspace.clone();
        let action_view = view.clone();
        let task = root.task;
        let action = if root.state == CommentState::Pending {
            Button::new(("comment-delete", numeric), "Delete")
                .variant(ButtonVariant::Secondary)
                .debug_selector(|| format!("comment-delete-{numeric}"))
                .track_focus(&action_focus)
                .on_click(move |_, window, cx| {
                    action_view.update(cx, |this, cx| this.leave_thread(id, window, cx));
                    update_workspace(&workspace, cx, |workspace, cx| {
                        workspace.delete_review_comment(task, id, cx);
                    });
                })
        } else {
            Button::new(
                ("comment-resolve", numeric),
                if resolved { "Reopen" } else { "Resolve" },
            )
            .variant(ButtonVariant::Secondary)
            .debug_selector(|| format!("comment-resolve-{numeric}"))
            .when(!resolved, |button| button.icon(IconName::Check))
            .track_focus(&action_focus)
            .on_click(move |_, _, cx| {
                if !resolved {
                    action_view.update(cx, |this, _| this.focus_folded = Some(id));
                }

                update_workspace(&workspace, cx, |workspace, cx| {
                    workspace.resolve_review_comment(task, id, !resolved, cx);
                });
            })
        };

        let send_label = if root.state == CommentState::Pending {
            "Add reply"
        } else {
            "Send"
        };
        let editor = reply_open.then(|| {
            let (cancel_view, send_view) = (view.clone(), view.clone());

            v_flex()
                .id(("comment-reply", numeric))
                .debug_selector(|| format!("comment-reply-{numeric}"))
                .key_context(REPLY_CONTEXT)
                .on_action(cx.listener(move |this, _: &CancelReply, _, cx| {
                    this.cancel_reply(id, cx);
                }))
                .role(Role::Group)
                .aria_label("Reply")
                .gap(px(8.))
                .px(px(12.))
                .py(px(8.))
                .border_b_1()
                .border_color(line)
                .child(reply_input)
                .child(
                    h_flex()
                        .gap(px(8.))
                        .justify_end()
                        .child(
                            Button::new(("comment-reply-cancel", numeric), "Cancel")
                                .variant(ButtonVariant::Ghost)
                                .debug_selector(|| format!("comment-reply-cancel-{numeric}"))
                                .track_focus(&cancel_focus)
                                .disabled(reply_sending)
                                .on_click(move |_, _, cx| {
                                    cancel_view.update(cx, |this, cx| this.cancel_reply(id, cx));
                                }),
                        )
                        .child(
                            Button::new(("comment-reply-send", numeric), send_label)
                                .variant(ButtonVariant::Primary)
                                .debug_selector(|| format!("comment-reply-send-{numeric}"))
                                .track_focus(&send_focus)
                                .disabled(reply_empty || reply_sending)
                                .on_click(move |_, _, cx| {
                                    send_view.update(cx, |this, cx| this.submit_reply(id, cx));
                                }),
                        ),
                )
        });

        let footer = h_flex()
            .gap(px(8.))
            .px(px(12.))
            .py(px(6.))
            .child(reply_open_button(id, &reply_button, &view))
            .child(div().flex_1())
            .child(action);

        let outdated = if root.outdated { ", outdated" } else { "" };
        let label = if root.anchor.step().is_some() {
            format!(
                "{} comment on {}: {}{outdated}",
                state_word(root),
                place_words(&root.anchor, name),
                first_words(&root.body)
            )
        } else {
            format!(
                "Comment by You on {}, {}{outdated}",
                place_words(&root.anchor, name),
                state_word(root),
            )
        };

        v_flex()
            .id(("comment-thread", numeric))
            .debug_selector(|| format!("comment-thread-{numeric}"))
            .role(Role::Group)
            .aria_label(label)
            .w_full()
            .min_w_0()
            .rounded(px(8.))
            .border_1()
            .border_color(line)
            .bg(raised)
            .child(
                v_flex()
                    .gap(px(6.))
                    .px(px(12.))
                    .py(px(10.))
                    .border_b_1()
                    .border_color(line)
                    .child(header)
                    .children(quote)
                    .children(body(root))
                    .children(reply_rows),
            )
            .children(editor)
            .child(footer)
            .children(reply_status(numeric, reply_sending, reply_sent))
            .children(error.map(|message| {
                div()
                    .px(px(12.))
                    .pb(px(8.))
                    .child(error_alert(("comment-error", numeric), message))
            }))
            .into_any_element()
    }

    pub(super) fn composer_row(
        &mut self,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let side = self
            .composer
            .open
            .as_ref()
            .and_then(Open::line)
            .map_or(DiffSide::New, |line| line.side);
        let card = self.composer_card(true, colors, cx);

        self.indented(side, card)
    }

    /// The comment box: its field, and Cancel and Add comment. `in_files` is set for a
    /// box that Files draws: only there a box can sit outdated at the top of its file.
    pub(super) fn composer_card(
        &mut self,
        in_files: bool,
        colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let outdated = in_files && matches!(self.composer_at(), Some(ComposerAt::Top { .. }));
        let sending = self.composer.is_sending();
        let Some(open) = self.composer.open.as_ref() else {
            return div().into_any_element();
        };
        let open_source = open.source;
        let error = open.error.clone();
        let (label, quoted, line_number) = match &open.anchor {
            CommentAnchor::Line(line) => {
                let file_name = line
                    .path
                    .file_name()
                    .map_or_else(String::new, |name| name.to_string_lossy().into_owned());

                (
                    format!(
                        "New comment on {file_name} line {}{}",
                        line.line,
                        if outdated { ", outdated" } else { "" }
                    ),
                    outdated.then(|| super::display_text(&line.text)),
                    line.line,
                )
            }
            CommentAnchor::Step(step) if step.step.is_some() => {
                (format!("New comment on step {}", step.title), None, 0)
            }
            CommentAnchor::Step(_) => ("New comment on the story".to_owned(), None, 0),
        };
        let empty = self.composer.input.read(cx).text().trim().is_empty();
        let (line, raised) = (colors.line, colors.raised);
        let view = cx.entity();
        let submit_view = view.clone();

        v_flex()
            .id("comment-composer")
            .debug_selector(|| "comment-composer".to_owned())
            .key_context(COMPOSER_CONTEXT)
            .role(Role::Group)
            .aria_label(label)
            .w_full()
            .min_w_0()
            .gap(px(8.))
            .p(px(10.))
            .rounded(px(8.))
            .border_1()
            .border_color(line)
            .bg(raised)
            .children(quoted.map(|text| {
                v_flex()
                    .gap(px(4.))
                    .child(
                        h_flex()
                            .id("comment-composer-outdated")
                            .debug_selector(|| "comment-composer-outdated".to_owned())
                            .gap(px(8.))
                            .child(
                                Label::new(format!("line {line_number}"))
                                    .size(LabelSize::Small)
                                    .color(Color::Faint),
                            )
                            .child(Tag::new("Outdated").tone(TagTone::Warn)),
                    )
                    .child(
                        div()
                            .border_l_2()
                            .border_color(line)
                            .pl(px(8.))
                            .min_w_0()
                            .flex()
                            .child(
                                Label::new(text)
                                    .mono()
                                    .size(LabelSize::XSmall)
                                    .color(Color::Faint)
                                    .truncate(),
                            ),
                    )
            }))
            .child(self.composer.input.clone())
            .children(error.map(|message| error_alert("comment-composer-error", message)))
            .child(
                h_flex()
                    .gap(px(8.))
                    .justify_end()
                    .child(
                        Button::new("comment-cancel", "Cancel")
                            .variant(ButtonVariant::Ghost)
                            .debug_selector(|| "comment-cancel".to_owned())
                            .on_click(move |_, _, cx| {
                                view.update(cx, ReviewView::cancel_composer);
                            }),
                    )
                    .child(
                        Button::new("comment-submit", submit_label(open_source))
                            .variant(ButtonVariant::Primary)
                            .debug_selector(|| "comment-submit".to_owned())
                            .disabled(empty || sending)
                            .on_click(move |_, _, cx| {
                                submit_view.update(cx, ReviewView::submit_composer);
                            }),
                    ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use swarm_protocol::{CommentAnchor, DiffSide, LineAnchor, TaskId};

    use super::*;

    fn comment(state: CommentState, delivered_at: Option<u64>) -> ReviewComment {
        ReviewComment {
            id: CommentId(1),
            task: TaskId(1),
            parent: None,
            source: ReviewSource::Live,
            anchor: CommentAnchor::Line(LineAnchor {
                worktree: PathBuf::from("/wt"),
                path: PathBuf::from("a.rs"),
                side: DiffSide::New,
                line: 1,
                text: String::new(),
                before: None,
                after: None,
            }),
            body: "Rename it".to_owned(),
            state,
            to: None,
            outdated: false,
            created_at: 0,
            sent_at: (state != CommentState::Pending).then_some(1_000),
            delivered_at,
        }
    }

    #[test]
    fn the_tag_follows_the_comment_from_pending_to_delivered() {
        let now = 100_000;

        assert_eq!(
            state_label(&comment(CommentState::Pending, None), now),
            ("Pending".to_owned(), TagTone::Warn)
        );
        assert_eq!(
            state_label(&comment(CommentState::Sent, None), now),
            ("In flight".to_owned(), TagTone::Accent)
        );
        assert_eq!(
            state_label(&comment(CommentState::Sent, Some(88_000)), now),
            ("Delivered 12s ago".to_owned(), TagTone::Ok)
        );
        assert_eq!(
            state_label(&comment(CommentState::Sent, Some(98_000)), now).0,
            "Delivered now"
        );
        assert_eq!(
            state_label(&comment(CommentState::Resolved, Some(88_000)), now),
            ("Resolved".to_owned(), TagTone::Neutral)
        );
    }

    #[test]
    fn a_screen_reader_hears_the_same_state() {
        assert_eq!(state_word(&comment(CommentState::Pending, None)), "Pending");
        assert_eq!(state_word(&comment(CommentState::Sent, None)), "In flight");
        assert_eq!(
            state_word(&comment(CommentState::Sent, Some(1))),
            "Delivered"
        );
        assert_eq!(
            state_word(&comment(CommentState::Resolved, None)),
            "Resolved"
        );
    }

    #[test]
    fn a_folded_thread_shows_the_first_words() {
        assert_eq!(first_words("Rename it"), "Rename it");
        assert_eq!(
            first_words("one two three four five six seven eight nine ten"),
            "one two three four five six seven eight\u{2026}"
        );
    }
}
