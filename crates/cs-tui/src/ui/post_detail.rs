//! Post detail screen — entry header + content + scrollable replies (oldest first).
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use cs_api::{Attendance, Attendee, Entry, EntryEdit, Patch, Reply, EVENTS_TOPIC};
use ratatui::layout::{Constraint, Direction, Layout, Rect, Size};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use ratatui::Frame;
use ratatui_image::picker::Picker;
use ratatui_image::protocol::Protocol;
use ratatui_image::{Image, Resize};
use time::OffsetDateTime;

use super::flag::{FlagPrompt, FlagPromptKey, MAX_FLAG_REASON};
use super::images::{entry_image_urls, reply_image_urls};
use super::markdown::{render_markdown_with, ImageUrls};
use super::text::edited_marker;
use super::theme::Theme;

/// How long after publishing the server still accepts an edit, in seconds
/// (v0.8.4 § Edit Entry: "within **5 minutes** of publishing"). Used for a
/// status-line hint only, never to withhold the key.
const EDIT_WINDOW_SECS: i64 = 5 * 60;

/// Label in front of the flag-reason field, so the prompt row and the width the
/// field is windowed into agree on how much room the text has.
const FLAG_PROMPT_LABEL: &str = "reason (optional): ";

/// An inline image reserved in the post-detail body: its source URL and the
/// logical line index where its blank-row gap begins. `render` overlays the
/// graphic onto the gap, clipped (not resized) against the viewport edges so it
/// scrolls like the rest of the body.
struct ImageSlot {
    url: String,
    start_line: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PostDetailIntent {
    /// Put text on the reader's clipboard.
    CopyText(String),
    /// Return to the previous screen.
    Back,
    /// Exit the app.
    Quit,
    /// Load the next page of replies using the held cursor.
    LoadMoreReplies,
    /// Re-fetch the replies from scratch.
    RefreshReplies,
    /// Start composing a reply to this post (empty editor).
    Reply,
    /// Start a reply pre-filled with a quote of the post (`Q`).
    QuoteReply,
    /// Bookmark this post.
    Bookmark,
    /// Bookmark the selected reply.
    BookmarkReply {
        reply_id: String,
    },
    /// Toggle watching this thread (subscribe to / unsubscribe from
    /// `thread_reply` notifications).
    ToggleWatch,
    /// Open a URL (the jukebox link) in the user's default browser.
    OpenUrl(String),
    /// Play (or toggle) the focused jukebox track. `None` when there's none —
    /// the app then treats `p` as pause for whatever is already playing.
    PlayJukebox(Option<super::audio::JukeboxTrack>),
    /// User confirmed deletion of the entry.
    DeleteEntryConfirmed,
    /// Tell the reader something without acting (a toast).
    Warn(String),
    /// `v` revealed or re-hid the post behind its content warning. The app
    /// fetches the post's image now: nothing behind a warning is fetched until
    /// the reader asks, so a reveal is the first moment it is wanted.
    ContentWarningToggled,
    /// Edit this entry (`e` with the post focused). Carries the current values
    /// of every field `PATCH /v1/posts/:id` accepts (v0.8.4 § Edit Entry) so the
    /// app can prefill an edit flow without re-fetching. The slug is absent on
    /// purpose: it is frozen once published and sending one is a `400`.
    EditEntry {
        post_id: String,
        content: String,
        title: Option<String>,
        topics: Vec<String>,
        is_public: bool,
        is_nsfw: bool,
    },
    /// Edit the selected reply (`e` with a reply selected). `content` is the
    /// only editable field (v0.8.4 § Edit Reply), so it is all that travels.
    EditReply {
        reply_id: String,
        content: String,
    },
    /// Report this entry (`F` with the post focused, after the reason prompt).
    /// `reason` is `None` when the prompt was submitted empty, which the spec
    /// allows (v0.8.4 § Flag an Entry).
    FlagEntry {
        post_id: String,
        reason: Option<String>,
    },
    /// Report the selected reply (`F` with a reply selected, after the prompt).
    FlagReply {
        reply_id: String,
        reason: Option<String>,
    },
    /// Attend the post's event (`a`, v0.9.8 § Attend), or stop attending it.
    SetAttending {
        post_id: String,
        attend: bool,
    },
    /// Load a page of the event's attendees (`A`, v0.9.8 § List Attendees).
    /// `cursor` is `None` for the first page.
    LoadAttendees {
        post_id: String,
        cursor: Option<String>,
    },
    None,
}

/// The event's attendee list as far as it has been loaded (`A`).
#[derive(Debug, Default)]
pub struct AttendeeList {
    pub items: Vec<Attendee>,
    /// Where the next page starts; `None` once everyone is loaded.
    pub cursor: Option<String>,
    /// A page is in flight.
    pub loading: bool,
    /// At least one page has arrived.
    pub loaded: bool,
    /// The list is on screen.
    pub shown: bool,
    pub error: Option<String>,
}

/// What an open flag-reason prompt reports. Captured when `F` is pressed, so
/// the report can never drift onto another target while the reason is typed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum FlagTarget {
    /// The entry itself, by post id (no reply was selected).
    Entry(String),
    /// One reply, by reply id.
    Reply(String),
}

impl FlagTarget {
    /// How the status line names this target while the prompt is open.
    fn label(&self) -> &'static str {
        match self {
            Self::Entry(_) => "this post",
            Self::Reply(_) => "this reply",
        }
    }
}

/// An open flag-reason prompt on this screen: the shared single-line field
/// (identical typing, caret keys, paste and cap everywhere `F` is bound) over
/// this screen's post-or-reply target.
type DetailFlagPrompt = FlagPrompt<FlagTarget>;

/// The intent that files `prompt`'s report. A blank (or all-whitespace) reason
/// travels as `None` rather than as `""`: the field is optional, and an empty
/// string only spends bytes to say nothing.
fn flag_intent(prompt: DetailFlagPrompt) -> PostDetailIntent {
    let reason = prompt.reason_to_send();
    match prompt.target {
        FlagTarget::Entry(post_id) => PostDetailIntent::FlagEntry { post_id, reason },
        FlagTarget::Reply(reply_id) => PostDetailIntent::FlagReply { reply_id, reason },
    }
}

/// Whether `created_at` could still be inside the server's edit window.
///
/// Fails OPEN: `created_at` is optional on both `Entry` and `Reply`, and a
/// timestamp this client never received answers `true`. A clock we do not have
/// must never be the reason a user is talked out of trying. This only picks the
/// wording of a status-line hint; the key itself is never gated, and the server
/// has the last word (v0.8.4 § Edit Entry answers `403` outside the window).
fn within_edit_window(created_at: Option<OffsetDateTime>) -> bool {
    match created_at {
        Some(t) => (OffsetDateTime::now_utc() - t).whole_seconds() <= EDIT_WINDOW_SECS,
        None => true,
    }
}

pub struct PostDetailScreen {
    pub entry: Entry,
    pub replies: Vec<Reply>,
    pub next_replies_cursor: Option<String>,
    pub loading_replies: bool,
    pub error: Option<String>,
    pub scroll: u16,
    /// Max scroll offset for the current content/viewport, recomputed each
    /// render (interior-mutable so `render(&self)` can record it). Scroll keys
    /// clamp to this so the body can't be scrolled off into empty space.
    pub max_scroll: Cell<u16>,
    /// Optional reply id to highlight (set when arriving from a reply notification).
    pub highlight_reply_id: Option<String>,
    /// Whether the viewer currently watches this thread (subscribed to its
    /// `thread_reply` notifications). `None` until the background status fetch
    /// resolves; set optimistically on `w` and reconciled by the toggle result.
    pub watching: Option<bool>,
    /// The reader's attendance at the post's event (v0.9.8 § Attendance
    /// Status): `None` until the status fetch answers, and always `None` for a
    /// post without an event.
    pub attendance: Option<Attendance>,
    /// An attend or stop-attending request is in flight, so `a` waits.
    pub attend_pending: bool,
    /// Why the last attendance call failed, shown in the event block.
    pub attendance_error: Option<String>,
    /// The attendee list `A` opens.
    pub attendees: AttendeeList,
    /// Currently selected reply (index into `replies`), driven by `J`/`K`. `None`
    /// means the post itself is the focus. Selecting a reply lets `b` bookmark it.
    pub selected_reply: Option<usize>,
    /// Logical line index where each reply begins, recorded during `compose_body`.
    reply_starts: RefCell<Vec<usize>>,
    /// Wrapped-row scroll offset of each reply, derived each render so `J`/`K`
    /// can scroll the selected reply into view.
    reply_anchors: RefCell<Vec<u16>>,
    /// Two-step delete: first `d` arms confirmation; `y` confirms.
    pub confirming_delete: bool,
    /// The flag-reason prompt opened by `F`, if any. While it is open it owns
    /// every printable key, so the app must route text-input decisions through
    /// [`PostDetailScreen::is_text_input`] and Esc through
    /// [`PostDetailScreen::cancel_flag_prompt`].
    flag_prompt: Option<DetailFlagPrompt>,
    /// Fixed-size, render-ready image protocols by URL, paired with the
    /// (width, height) cell box they were encoded for so a terminal resize forces
    /// a rebuild. Built lazily from `image_bytes` the first time an image scrolls
    /// into view, then reused every frame (so scrolling doesn't re-encode). The
    /// fixed size lets the static `Image` widget clip — rather than resize — the
    /// image at the viewport edge. Only populated on graphics-capable terminals.
    protocols: RefCell<HashMap<String, (Protocol, Size)>>,
    /// Raw fetched image bytes by URL. Filled by the background fetch event;
    /// decoded into `protocols` on demand. Lives and dies with the screen.
    image_bytes: RefCell<HashMap<String, Vec<u8>>>,
    /// Image URLs already requested from the network, so the fetch driver doesn't
    /// re-spawn a fetch for one already in flight or cached.
    requested: RefCell<HashSet<String>>,
    /// Inline image placeholders recorded by `compose_body` (URL + the logical
    /// line where its reserved blank-row gap starts), consumed by `render` to
    /// overlay each image onto its gap. Recomputed every frame.
    image_slots: RefCell<Vec<ImageSlot>>,
    /// Whether the reader has asked to see past the entry's content warning
    /// (`v`). v0.9.0 § Create Entry: clients show `CW: <warning>` and reveal the
    /// title, body and attachments only on request, so this starts false and
    /// nothing behind the warning is drawn or fetched until it flips.
    cw_revealed: bool,
    /// Image URLs whose fetch failed. A picture that will never arrive gets no
    /// reserved gap and keeps its link in the text, or the reader is left an
    /// unexplained blank hole with the URL hidden.
    image_failed: RefCell<HashSet<String>>,
}

impl PostDetailScreen {
    pub fn new(entry: Entry) -> Self {
        Self {
            entry,
            replies: Vec::new(),
            next_replies_cursor: None,
            loading_replies: true,
            error: None,
            scroll: 0,
            max_scroll: Cell::new(0),
            highlight_reply_id: None,
            watching: None,
            attendance: None,
            attend_pending: false,
            attendance_error: None,
            attendees: AttendeeList::default(),
            selected_reply: None,
            reply_starts: RefCell::new(Vec::new()),
            reply_anchors: RefCell::new(Vec::new()),
            confirming_delete: false,
            flag_prompt: None,
            protocols: RefCell::new(HashMap::new()),
            image_bytes: RefCell::new(HashMap::new()),
            requested: RefCell::new(HashSet::new()),
            image_slots: RefCell::new(Vec::new()),
            cw_revealed: false,
            image_failed: RefCell::new(HashSet::new()),
        }
    }

    /// Record that `url` could not be fetched (see `image_failed`).
    pub fn note_image_failed(&self, url: &str) {
        self.image_failed.borrow_mut().insert(url.to_string());
    }

    /// Whether `url` is a picture that will be drawn inline: not one that
    /// failed to arrive.
    fn drawable(&self, url: &str) -> bool {
        !self.image_failed.borrow().contains(url)
    }

    /// The warning the entry is currently masked behind, or `None` when it has
    /// none or the reader has revealed it.
    fn masking_cw(&self) -> Option<&str> {
        self.entry.cw().filter(|_| !self.cw_revealed)
    }

    /// What `Q` quotes from the post: its first line, or while it is masked
    /// only its warning, so a quote-reply cannot republish what the reader has
    /// not chosen to see.
    #[must_use]
    pub fn quote_text(&self) -> String {
        match self.masking_cw() {
            Some(cw) => format!("CW: {cw}"),
            None => self
                .entry
                .content
                .lines()
                .next()
                .unwrap_or_default()
                .to_string(),
        }
    }

    /// Record the latest known watch state for this thread (from the status
    /// fetch on open or a watch/unwatch toggle result).
    pub fn set_watching(&mut self, watching: bool) {
        self.watching = Some(watching);
    }

    /// Fold in an attendance status, from the fetch on open or from an attend
    /// or stop-attending call (all three answer with the same shape).
    ///
    /// A change in whether the reader is going changes the attendee list too,
    /// so a list that was loaded is dropped and, if it is on screen, the caller
    /// is told to fetch it again (`true`).
    pub fn apply_attendance(&mut self, result: Result<Attendance, String>) -> bool {
        self.attend_pending = false;
        match result {
            Ok(status) => {
                let changed = self
                    .attendance
                    .as_ref()
                    .is_some_and(|a| a.attending != status.attending);
                self.attendance = Some(status);
                self.attendance_error = None;
                if changed && self.attendees.loaded {
                    let shown = self.attendees.shown;
                    self.attendees = AttendeeList {
                        shown,
                        loading: shown,
                        ..AttendeeList::default()
                    };
                    return shown;
                }
                false
            }
            Err(msg) => {
                self.attendance_error = Some(msg);
                false
            }
        }
    }

    /// Fold in a page of attendees. `more` says whether it continues the list
    /// or starts it.
    pub fn apply_attendees(
        &mut self,
        result: Result<(Vec<Attendee>, Option<String>), String>,
        more: bool,
    ) {
        let list = &mut self.attendees;
        list.loading = false;
        match result {
            Ok((items, cursor)) => {
                if more {
                    list.items.extend(items);
                } else {
                    list.items = items;
                }
                list.cursor = cursor;
                list.loaded = true;
                list.error = None;
            }
            Err(msg) => list.error = Some(msg),
        }
    }

    /// The post's event when the reader may see it: there is one, and no
    /// content warning is holding it back.
    fn visible_event(&self) -> Option<&cs_api::Event> {
        self.entry
            .event
            .as_ref()
            .filter(|_| self.masking_cw().is_none())
    }

    /// `a`: attend, or stop attending. Stopping is always allowed (§ Stop
    /// Attending); attending is refused locally only once the server has said
    /// attendance is closed, since that answer is a certain `409`.
    fn attend_key(&mut self) -> PostDetailIntent {
        if self.entry.event.is_none() {
            return PostDetailIntent::None;
        }
        if self.visible_event().is_none() {
            return PostDetailIntent::Warn("v shows the post first".to_string());
        }
        if self.attend_pending {
            return PostDetailIntent::None;
        }
        let attending = self.attendance.as_ref().is_some_and(|a| a.attending);
        if !attending && self.attendance.as_ref().is_some_and(|a| !a.open) {
            return PostDetailIntent::Warn("attendance has closed for this event".to_string());
        }
        self.attend_pending = true;
        PostDetailIntent::SetAttending {
            post_id: self.entry.post_id.clone(),
            attend: !attending,
        }
    }

    /// `A`: show who is going, then each press loads the next page, and once
    /// everyone is listed it hides the list again.
    fn attendees_key(&mut self) -> PostDetailIntent {
        if self.visible_event().is_none() || self.attendees.loading {
            return PostDetailIntent::None;
        }
        let post_id = self.entry.post_id.clone();
        let list = &mut self.attendees;
        if !list.shown {
            list.shown = true;
            if list.loaded {
                return PostDetailIntent::None;
            }
            list.loading = true;
            return PostDetailIntent::LoadAttendees {
                post_id,
                cursor: None,
            };
        }
        match list.cursor.clone() {
            Some(cursor) => {
                list.loading = true;
                PostDetailIntent::LoadAttendees {
                    post_id,
                    cursor: Some(cursor),
                }
            }
            None => {
                list.shown = false;
                PostDetailIntent::None
            }
        }
    }

    /// The event block's lines below the event itself: who is going, whether
    /// the reader is, and the attendee list when it is open.
    fn attendance_lines(&self, theme: &Theme) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        let status = match &self.attendance {
            Some(a) => {
                let mut text = format!("  {} going", a.attendees_count);
                if a.attending {
                    text.push_str(" · you're going");
                }
                if !a.open {
                    text.push_str(" · attendance closed");
                }
                text
            }
            None if self.attendance_error.is_none() => "  checking who's going…".to_string(),
            None => String::new(),
        };
        if !status.is_empty() {
            let style = if self.attendance.as_ref().is_some_and(|a| a.attending) {
                theme.success_style()
            } else {
                theme.muted_style()
            };
            lines.push(Line::from(Span::styled(status, style)));
        }
        if let Some(err) = &self.attendance_error {
            lines.push(Line::from(Span::styled(
                format!("  {err}"),
                theme.error_style(),
            )));
        }
        let list = &self.attendees;
        if list.shown {
            if list.loading && list.items.is_empty() {
                lines.push(Line::from(Span::styled(
                    "  loading who's going…",
                    theme.muted_style(),
                )));
            } else if list.loaded && list.items.is_empty() {
                lines.push(Line::from(Span::styled(
                    "  nobody yet",
                    theme.muted_style(),
                )));
            } else if !list.items.is_empty() {
                let names = list
                    .items
                    .iter()
                    .map(|a| format!("@{}", a.username))
                    .collect::<Vec<_>>()
                    .join(", ");
                let more = if list.cursor.is_some() {
                    " … (A for more)"
                } else {
                    ""
                };
                lines.push(Line::from(vec![
                    Span::styled("  going  ", theme.muted_style()),
                    Span::styled(names, theme.accent_style()),
                    Span::styled(more, theme.muted_style()),
                ]));
            }
            if let Some(err) = &list.error {
                lines.push(Line::from(Span::styled(
                    format!("  {err}"),
                    theme.error_style(),
                )));
            }
        }
        lines
    }

    /// Whether a field on this screen currently owns the keyboard, i.e. the
    /// flag-reason prompt is open. The app consults this before its global
    /// shortcuts so a typed `?`, `i`, `S` or digit lands in the reason instead
    /// of opening help, toggling images, shuffling or jumping sections.
    pub fn is_text_input(&self) -> bool {
        self.flag_prompt.is_some()
    }

    /// Close the flag-reason prompt without filing anything, answering `true`
    /// only when there was one to close.
    ///
    /// The app intercepts Esc before the screen sees it, so it has to offer the
    /// prompt the first Esc (the same shape as the topics filter box); a `false`
    /// answer means Esc keeps its usual "go back" meaning.
    pub fn cancel_flag_prompt(&mut self) -> bool {
        self.flag_prompt.take().is_some()
    }

    /// Fold a successful entry edit into the entry on screen: apply exactly the
    /// fields `edit` carried and stamp `edited_at`, so the "(edited)" marker
    /// appears without a round trip.
    ///
    /// v0.8.4 § Edit Entry returns only the echoed `postId`, so there is nothing
    /// to merge from the response, and `created_at` is deliberately left alone
    /// ("`createdAt` never changes"). The stamp is this machine's clock, an
    /// approximation of the server's `editedAt` that drives nothing but the
    /// marker; a later re-fetch replaces it with the real value.
    ///
    /// Answers whether the event changed, in which case the attendance shown
    /// is stale (a moved start can reopen a closed event) and the caller
    /// should fetch it again.
    pub fn apply_entry_edit(&mut self, edit: &EntryEdit) -> bool {
        if let Some(content) = &edit.content {
            self.entry.content = content.clone();
        }
        if let Some(title) = &edit.title {
            // Removing a title and setting one are the same field on the wire;
            // `is_remove` is what tells them apart (v0.8.4 § Edit Entry: "Send
            // `\"\"` to remove a title").
            self.entry.title = if title.is_remove() {
                None
            } else {
                Some(title.as_str().to_string())
            };
        }
        if let Some(topics) = &edit.topics {
            self.entry.topics = topics.clone();
        }
        if let Some(is_public) = edit.is_public {
            self.entry.is_public = is_public;
        }
        if let Some(is_nsfw) = edit.is_nsfw {
            self.entry.is_nsfw = is_nsfw;
        }
        if let Some(cw) = &edit.content_warning {
            // `""` is the removal (v0.9.0 § Edit Entry); `Entry::cw` already
            // reads a blank warning as none, so storing it as sent is enough.
            self.entry.content_warning = Some(cw.clone());
        }
        if let Some(attachments) = &edit.attachments {
            self.entry.attachments = attachments.clone();
        }
        // The event, and the `events` topic the server keeps in step with it
        // (v0.9.8 § Events: "An entry with an event carries the topic
        // `events`; one without an event never does").
        let refetch = match &edit.event {
            Patch::Skip => false,
            Patch::Set(event) => {
                self.entry.event = Some(event.clone());
                self.forget_attendance();
                true
            }
            Patch::Clear => {
                self.entry.event = None;
                self.forget_attendance();
                false
            }
        };
        let has_event = self.entry.event.is_some();
        let tagged = self.entry.topics.iter().any(|t| t == EVENTS_TOPIC);
        if has_event && !tagged {
            self.entry.topics.push(EVENTS_TOPIC.to_string());
        } else if !has_event && tagged {
            self.entry.topics.retain(|t| t != EVENTS_TOPIC);
        }
        self.entry.edited_at = Some(OffsetDateTime::now_utc());
        refetch
    }

    /// Take a fresh copy of the entry (the re-read after an edit). Answers
    /// whether it brought an event the screen did not show, so the caller
    /// should fetch the attendance for it.
    pub fn replace_entry(&mut self, fresh: Entry) -> bool {
        let changed = fresh.event != self.entry.event;
        if changed {
            self.forget_attendance();
        }
        let has_event = fresh.event.is_some();
        self.entry = fresh;
        changed && has_event
    }

    /// Drop what is known about attendance, for an event that changed.
    fn forget_attendance(&mut self) {
        self.attendance = None;
        self.attendance_error = None;
        self.attend_pending = false;
        self.attendees = AttendeeList::default();
    }

    /// Fold a successful reply edit into the reply with `reply_id`, marking it
    /// edited the same way [`Self::apply_entry_edit`] marks the entry. Answers
    /// `false` when that reply is not on this page, which is the caller's cue to
    /// refresh instead.
    ///
    /// `content` is the only editable field (v0.8.4 § Edit Reply), and editing
    /// does not bump the thread, so no counter is touched here either.
    pub fn apply_reply_edit(&mut self, reply_id: &str, content: String) -> bool {
        match self.replies.iter_mut().find(|r| r.reply_id == reply_id) {
            Some(reply) => {
                reply.content = content;
                reply.edited_at = Some(OffsetDateTime::now_utc());
                true
            }
            None => false,
        }
    }

    /// Remember fetched bytes for `url`. Drops any stale decoded protocol so the
    /// next render rebuilds it from the fresh bytes.
    pub fn cache_image_bytes(&self, url: String, bytes: Vec<u8>) {
        self.protocols.borrow_mut().remove(&url);
        self.image_bytes.borrow_mut().insert(url, bytes);
    }

    /// Whether `url`'s bytes are already cached (so no fetch is needed).
    pub fn has_image_bytes(&self, url: &str) -> bool {
        self.image_bytes.borrow().contains_key(url)
    }

    /// Record that `url` has been requested from the network; returns `true` only
    /// the first time, so the caller spawns exactly one fetch per URL.
    pub fn mark_requested(&self, url: String) -> bool {
        self.requested.borrow_mut().insert(url)
    }

    /// The post's own inline image: its first markdown/attachment image, or — for
    /// a jukebox post that carries no image — the track's cover-art thumbnail.
    ///
    /// `None` while a content warning masks the post, so the image is neither
    /// drawn nor fetched before the reader asks for it.
    fn post_image_url(&self) -> Option<String> {
        if self.masking_cw().is_some() {
            return None;
        }
        entry_image_urls(&self.entry)
            .into_iter()
            .next()
            .or_else(|| super::audio::entry_cover_art_url(&self.entry))
    }

    /// Every image URL the post detail can show — the post's, then each reply's
    /// first image — in body order. Drives the fetch loop in `App`.
    pub fn all_image_urls(&self) -> Vec<String> {
        let mut urls = Vec::new();
        if let Some(u) = self.post_image_url() {
            urls.push(u);
        }
        for reply in &self.replies {
            if let Some(u) = reply_image_urls(reply).into_iter().next() {
                urls.push(u);
            }
        }
        urls
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> PostDetailIntent {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return PostDetailIntent::Quit;
        }
        // An open reason prompt is a text field, so it swallows every key before
        // any of the screen's own bindings can read it as a command.
        if self.flag_prompt.is_some() {
            return self.handle_flag_prompt_key(key);
        }
        // While arming delete, only `y` confirms; anything else cancels the arming.
        if self.confirming_delete {
            self.confirming_delete = false;
            if matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y')) {
                return PostDetailIntent::DeleteEntryConfirmed;
            }
            return PostDetailIntent::None;
        }
        match key.code {
            KeyCode::Backspace => PostDetailIntent::Back,
            // v0.9.8 `repliesDisabled`: nobody can reply, the author included,
            // and "clients should hide their reply action". The key stays bound
            // so a press says why rather than doing nothing.
            KeyCode::Char('R' | 'Q') if self.entry.replies_disabled => {
                PostDetailIntent::Warn("replies are turned off on this post".to_string())
            }
            KeyCode::Char('R') => PostDetailIntent::Reply,
            KeyCode::Char('Q') => PostDetailIntent::QuoteReply,
            // v0.9.8 § Events: attend, and see who else is.
            KeyCode::Char('a') => self.attend_key(),
            KeyCode::Char('A') => self.attendees_key(),
            // J/K move a reply selection (capitalized so j/k still scroll),
            // and the arrows do the same once the reader has scrolled down to
            // the replies: someone reading a thread reaches for the arrow keys,
            // not for shift. Until then the arrows are a line scroll, so Down
            // on a freshly opened post reads the post rather than leaping past
            // it (see `arrows_select_replies`); J is the ungated "take me to
            // the replies" key. Line scrolling always stays on j/k, space,
            // PgUp/PgDn and g/G. The selected reply scrolls into view via the
            // recorded anchors.
            KeyCode::Char('J') if !self.replies.is_empty() => self.select_next_reply(),
            KeyCode::Down if self.arrows_select_replies() => self.select_next_reply(),
            KeyCode::Char('K') | KeyCode::Up if self.selected_reply.is_some() => {
                self.select_prev_reply();
                PostDetailIntent::None
            }
            // `b` bookmarks the selected reply, or the post when none is selected.
            KeyCode::Char('b') => match self.selected_reply.and_then(|i| self.replies.get(i)) {
                Some(r) => PostDetailIntent::BookmarkReply {
                    reply_id: r.reply_id.clone(),
                },
                None => PostDetailIntent::Bookmark,
            },
            // `e` edits whatever is focused: the selected reply, else the post.
            // It is never gated on authorship, supporter status or the 5-minute
            // window, none of which the client knows for certain, so the
            // server's 403 surfaces like any other error, exactly as `d` already
            // behaves here (v0.8.4 § Edit Entry, § Edit Reply).
            // Not while the post is masked: the edit flow opens on the body, and
            // `e` is offered on every post, the reader's own or not, so it
            // would show what the warning is holding back. `v` first.
            KeyCode::Char('e') if self.selected_reply.is_none() && self.masking_cw().is_some() => {
                PostDetailIntent::None
            }
            KeyCode::Char('e') => self.edit_intent(),
            // `F` reports whatever is focused, after an optional reason.
            KeyCode::Char('F') => {
                self.flag_prompt = Some(FlagPrompt::new(self.flag_target()));
                PostDetailIntent::None
            }
            // `w` watches / unwatches the thread (post-level, ignores reply selection).
            KeyCode::Char('w') => PostDetailIntent::ToggleWatch,
            // Reveal the post behind its content warning, or hide it again.
            KeyCode::Char('v') if self.entry.cw().is_some() => {
                self.cw_revealed = !self.cw_revealed;
                PostDetailIntent::ContentWarningToggled
            }
            // `l` copies the entry's permalink. Only when it has a slug: a
            // link built from a missing half would 404, which is worse than
            // the key doing nothing.
            KeyCode::Char('l') => match self.entry.slug.as_deref().and_then(|slug| {
                super::clipboard::entry_permalink(&self.entry.author_username, slug)
            }) {
                Some(url) => PostDetailIntent::CopyText(url),
                None => PostDetailIntent::None,
            },
            // `o` opens the jukebox link in the browser — the selected reply's
            // link when one is selected, otherwise the post's.
            KeyCode::Char('o') => match self.jukebox_url() {
                Some(url) => PostDetailIntent::OpenUrl(url),
                None => PostDetailIntent::None,
            },
            // `p` plays the focused jukebox track (selected reply's, else the
            // post's); the app toggles pause when it's already playing.
            KeyCode::Char('p') => PostDetailIntent::PlayJukebox(self.focused_track()),
            // `d` deletes the post, never a reply, so with a reply selected it
            // refuses rather than arming a delete of the whole thread, which
            // with `confirm_deletes = false` used to go through at once. Every
            // other key here acts on the selected reply, so the reader has
            // every reason to expect `d` to as well.
            KeyCode::Char('d') if self.selected_reply.is_some() => PostDetailIntent::Warn(
                "d deletes the whole post · select the post (K to the top) first".to_string(),
            ),
            KeyCode::Char('d') => {
                if crate::config::get().confirm_deletes {
                    self.confirming_delete = true;
                    PostDetailIntent::None
                } else {
                    PostDetailIntent::DeleteEntryConfirmed
                }
            }
            KeyCode::Char('j') | KeyCode::Down => {
                // At the bottom, scrolling down pulls the next page of replies
                // automatically rather than scrolling into empty space.
                if self.scroll >= self.max_scroll.get()
                    && self.next_replies_cursor.is_some()
                    && !self.loading_replies
                {
                    self.loading_replies = true;
                    return PostDetailIntent::LoadMoreReplies;
                }
                self.scroll = self.scroll.saturating_add(1).min(self.max_scroll.get());
                PostDetailIntent::None
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.scroll = self.scroll.saturating_sub(1);
                PostDetailIntent::None
            }
            KeyCode::PageDown | KeyCode::Char(' ') => {
                self.scroll = self.scroll.saturating_add(10).min(self.max_scroll.get());
                PostDetailIntent::None
            }
            KeyCode::PageUp => {
                self.scroll = self.scroll.saturating_sub(10);
                PostDetailIntent::None
            }
            KeyCode::Char('g') | KeyCode::Home => {
                self.scroll = 0;
                PostDetailIntent::None
            }
            KeyCode::Char('G') | KeyCode::End => {
                self.scroll = self.max_scroll.get();
                PostDetailIntent::None
            }
            // The same in-flight guard the `j` path has: without it, two `n`s
            // fetched the same page of replies twice.
            KeyCode::Char('n') if self.next_replies_cursor.is_some() && !self.loading_replies => {
                self.loading_replies = true;
                PostDetailIntent::LoadMoreReplies
            }
            KeyCode::Char('r') => {
                self.replies.clear();
                self.next_replies_cursor = None;
                self.loading_replies = true;
                self.error = None;
                PostDetailIntent::RefreshReplies
            }
            _ => PostDetailIntent::None,
        }
    }

    /// Keys while the flag-reason prompt is open, delegated to the shared field
    /// so reporting types the same here as it does on the feeds: Enter files the
    /// report, Esc abandons it, and everything else is text or caret movement.
    fn handle_flag_prompt_key(&mut self, key: KeyEvent) -> PostDetailIntent {
        let Some(outcome) = self.flag_prompt.as_mut().map(|p| p.handle_key(key)) else {
            return PostDetailIntent::None;
        };
        match outcome {
            FlagPromptKey::Consumed => PostDetailIntent::None,
            // The local mirror of `cancel_flag_prompt`, for whenever Esc does
            // reach the screen.
            FlagPromptKey::Cancelled => {
                self.flag_prompt = None;
                PostDetailIntent::None
            }
            FlagPromptKey::Submitted => match self.flag_prompt.take() {
                Some(prompt) => flag_intent(prompt),
                None => PostDetailIntent::None,
            },
        }
    }

    /// Insert bracketed-paste text into the flag-reason prompt. A no-op when no
    /// prompt is open, since this screen captures no other text.
    pub fn paste_text(&mut self, text: &str) {
        if let Some(prompt) = self.flag_prompt.as_mut() {
            prompt.paste(text);
        }
    }

    /// What `e` edits: the selected reply, or the post when none is selected.
    /// Mirrors how `b` targets the selection before falling back to the post.
    fn edit_intent(&self) -> PostDetailIntent {
        match self.selected_reply.and_then(|i| self.replies.get(i)) {
            Some(reply) => PostDetailIntent::EditReply {
                reply_id: reply.reply_id.clone(),
                content: reply.content.clone(),
            },
            None => PostDetailIntent::EditEntry {
                post_id: self.entry.post_id.clone(),
                content: self.entry.content.clone(),
                title: self.entry.title.clone(),
                topics: self.entry.topics.clone(),
                is_public: self.entry.is_public,
                is_nsfw: self.entry.is_nsfw,
            },
        }
    }

    /// What `F` reports, resolved once at the keypress with the same selection
    /// precedence as [`Self::edit_intent`].
    fn flag_target(&self) -> FlagTarget {
        match self.selected_reply.and_then(|i| self.replies.get(i)) {
            Some(reply) => FlagTarget::Reply(reply.reply_id.clone()),
            None => FlagTarget::Entry(self.entry.post_id.clone()),
        }
    }

    /// The publish time of whatever `e` would edit, which is `None` whenever the
    /// server did not send one. Only [`within_edit_window`] reads it.
    fn focused_created_at(&self) -> Option<OffsetDateTime> {
        match self.selected_reply.and_then(|i| self.replies.get(i)) {
            Some(reply) => reply.created_at,
            None => self.entry.created_at,
        }
    }

    pub fn apply_replies_initial(&mut self, result: Result<(Vec<Reply>, Option<String>), String>) {
        self.loading_replies = false;
        match result {
            Ok((replies, cursor)) => {
                self.replies = replies;
                self.next_replies_cursor = cursor;
                self.error = None;
                // The list changed out from under any selection.
                self.selected_reply = None;
            }
            Err(msg) => self.error = Some(msg),
        }
    }

    /// The jukebox link to open with `o`: the selected reply's when a reply is
    /// selected and carries one, otherwise the post's. Mirrors how `b` targets
    /// the selection before falling back to the post.
    fn jukebox_url(&self) -> Option<String> {
        if let Some(reply) = self.selected_reply.and_then(|i| self.replies.get(i)) {
            if let Some(url) = super::audio::jukebox_url(&reply.attachments) {
                return Some(url);
            }
        }
        if self.masking_cw().is_some() {
            return None;
        }
        super::audio::jukebox_url(&self.entry.attachments)
    }

    /// The jukebox track to play with `p`, same selection precedence as
    /// [`Self::jukebox_url`].
    fn focused_track(&self) -> Option<super::audio::JukeboxTrack> {
        if let Some(reply) = self.selected_reply.and_then(|i| self.replies.get(i)) {
            if let Some(track) = super::audio::jukebox_track(&reply.attachments) {
                return Some(track);
            }
        }
        if self.masking_cw().is_some() {
            return None;
        }
        super::audio::jukebox_track(&self.entry.attachments)
    }

    /// Scroll so reply `i` sits at the top of the viewport (best effort, using
    /// the anchors recorded at the last render).
    fn scroll_to_reply(&mut self, i: usize) {
        if let Some(&anchor) = self.reply_anchors.borrow().get(i) {
            self.scroll = anchor.min(self.max_scroll.get());
        }
    }

    /// Whether the arrows move the reply selection yet, or are still a plain
    /// line scroll.
    ///
    /// They only take over once the body has been scrolled down to the replies
    /// — the first reply's anchor has reached the top of the view — so Down on
    /// a freshly opened long post reads the post instead of jumping past it to
    /// the thread. `J` is the explicit "take me to the replies" key and is
    /// never gated. Two edge cases fold into the same test: with the whole
    /// thread already on screen there is nothing to scroll through, so the
    /// threshold is capped at `max_scroll` and the arrows select straight away;
    /// and with no anchors recorded yet (no render since the replies arrived)
    /// the arrows scroll, which self-corrects on the next frame.
    fn arrows_select_replies(&self) -> bool {
        if self.replies.is_empty() {
            return false;
        }
        // Once a reply is selected the arrows stay on the selection, wherever
        // the view has been scrolled to.
        if self.selected_reply.is_some() {
            return true;
        }
        self.reply_anchors
            .borrow()
            .first()
            .is_some_and(|&first| self.scroll >= first.min(self.max_scroll.get()))
    }

    /// Move the reply selection one forward. With nothing selected it enters
    /// the thread at the first reply at or below the fold, so entering the
    /// replies never scrolls the view backwards over what has just been read.
    /// On the last loaded reply it pulls the next page instead of sitting dead,
    /// which is what `j` already does at the bottom of the scroll: holding the
    /// key keeps the thread coming.
    fn select_next_reply(&mut self) -> PostDetailIntent {
        let last = self.replies.len().saturating_sub(1);
        let next = match self.selected_reply {
            Some(i) if i >= last => {
                if self.next_replies_cursor.is_some() && !self.loading_replies {
                    self.loading_replies = true;
                    return PostDetailIntent::LoadMoreReplies;
                }
                last
            }
            Some(i) => i + 1,
            None => {
                let anchors = self.reply_anchors.borrow();
                match anchors.iter().position(|&a| a >= self.scroll) {
                    Some(i) => i.min(last),
                    // Scrolled below every reply: enter at the last one. With
                    // no anchors at all (no frame yet) there is nothing to be
                    // below, so enter at the top of the thread.
                    None if anchors.is_empty() => 0,
                    None => last,
                }
            }
        };
        self.selected_reply = Some(next);
        self.scroll_to_reply(next);
        PostDetailIntent::None
    }

    /// Move the reply selection one back. Past the first reply the selection is
    /// dropped rather than clamped, leaving the scroll where it is: focus
    /// returns to the post (what `b`, `e`, `F` and `d` then act on) and further
    /// `k`/Up scroll back up through the body, so the arrows alone walk the
    /// whole thread in both directions.
    fn select_prev_reply(&mut self) {
        match self.selected_reply {
            Some(0) | None => self.selected_reply = None,
            Some(i) => {
                self.selected_reply = Some(i - 1);
                self.scroll_to_reply(i - 1);
            }
        }
    }

    /// One mouse-wheel notch, as a scroll of the body.
    ///
    /// `App` synthesises Up/Down for the wheel, and those now move the reply
    /// selection, so the wheel needs its own path: a reader spinning the wheel
    /// is scrolling, and must not thereby retarget `b`, `e`, `d` and `F` onto a
    /// reply they never chose.
    pub fn wheel_scroll(&mut self, up: bool) {
        self.scroll = if up {
            self.scroll.saturating_sub(1)
        } else {
            self.scroll.saturating_add(1).min(self.max_scroll.get())
        };
    }

    pub fn apply_replies_more(&mut self, result: Result<(Vec<Reply>, Option<String>), String>) {
        self.loading_replies = false;
        match result {
            Ok((mut replies, cursor)) => {
                self.replies.append(&mut replies);
                self.next_replies_cursor = cursor;
                self.error = None;
            }
            Err(msg) => self.error = Some(msg),
        }
    }

    pub fn render(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        theme: &Theme,
        images_on: bool,
        picker: Option<&Picker>,
    ) {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(theme.border_style())
            .title(Span::styled(
                format!(" post · @{} ", self.entry.author_username),
                theme.heading_style(),
            ));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        // The flag-reason field takes a row of its own between the body and the
        // status line, and gives it back the moment the prompt closes.
        let prompt_open = self.flag_prompt.is_some();
        let constraints: Vec<Constraint> = if prompt_open {
            vec![
                Constraint::Min(1),
                Constraint::Length(1),
                Constraint::Length(1),
            ]
        } else {
            vec![Constraint::Min(1), Constraint::Length(1)]
        };
        let layout = Layout::default()
            .direction(Direction::Vertical)
            .constraints(constraints)
            .split(inner);
        let (body_area, prompt_area, status_area) = if prompt_open {
            (layout[0], Some(layout[1]), layout[2])
        } else {
            (layout[0], None, layout[1])
        };

        // Images are drawn inline in the body flow, each into a reserved blank-row
        // gap, on graphics-capable terminals with images enabled and enough room.
        // Otherwise the body is plain text and `compose_body` surfaces the image
        // URL instead. Each gap is capped at half the pane so text stays visible.
        let inline_images = images_on && picker.is_some() && body_area.height > 4;
        let img_rows: u16 = if inline_images {
            crate::config::get()
                .image_height
                .min(body_area.height / 2)
                .max(1)
        } else {
            0
        };

        // OSC 8 hyperlinks make URLs in the body clickable even when long enough
        // to wrap (which defeats the terminal's own URL detection); off falls back
        // to plain text. Independent of graphics support.
        let hyperlinks_on = crate::config::get().hyperlinks;
        let lines = self.compose_body(theme, inline_images, img_rows);

        // The whole body is the text area; images overlay the blank gaps within it.
        let text_area = body_area;

        // Bound the scroll to the wrapped content height so the body can't be
        // scrolled off into empty space. Count wrapped rows per logical line
        // (ceil(line width / columns)); close enough to ratatui's word wrap to
        // keep `j`/`G` from running past the end.
        let cols = u32::from(text_area.width).max(1);
        // Single pass: total wrapped rows (for max_scroll), each reply's start
        // offset (so `J`/`K` can scroll it into view), and each image gap's start
        // offset (so it can be overlaid at the right screen row).
        let reply_starts = self.reply_starts.borrow();
        let slots = self.image_slots.borrow();
        let mut anchors: Vec<u16> = Vec::with_capacity(reply_starts.len());
        let mut slot_offsets: Vec<u32> = Vec::with_capacity(slots.len());
        let mut acc: u32 = 0;
        let mut si = 0;
        let mut sj = 0;
        let row_count = |w: u32| if w <= cols { 1 } else { w.div_ceil(cols) + 1 };
        for (idx, l) in lines.iter().enumerate() {
            while si < reply_starts.len() && reply_starts[si] == idx {
                anchors.push(acc.min(u32::from(u16::MAX)) as u16);
                si += 1;
            }
            while sj < slots.len() && slots[sj].start_line == idx {
                slot_offsets.push(acc);
                sj += 1;
            }
            acc += row_count(l.width() as u32);
        }
        while si < reply_starts.len() {
            anchors.push(acc.min(u32::from(u16::MAX)) as u16);
            si += 1;
        }
        while sj < slots.len() {
            slot_offsets.push(acc);
            sj += 1;
        }
        drop(reply_starts);
        *self.reply_anchors.borrow_mut() = anchors;
        let wrapped_rows = acc;
        let max_scroll = wrapped_rows
            .saturating_sub(u32::from(text_area.height))
            .min(u32::from(u16::MAX)) as u16;
        self.max_scroll.set(max_scroll);
        let scroll = self.scroll.min(max_scroll);

        // Find every URL in the body before the paragraph consumes the lines, so
        // `render` can overlay OSC 8 hyperlinks once the glyphs are on screen.
        let link_targets = if hyperlinks_on {
            super::hyperlink::find_link_targets(&lines, text_area.width)
        } else {
            Vec::new()
        };

        let para = Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0));
        frame.render_widget(para, text_area);

        // Overlay each inline image onto its reserved gap. The protocol is encoded
        // once at the full gap size, so the image is always drawn full-size; when
        // only part of its gap is on screen the static `Image` widget *clips* it
        // (not resizes it) against the viewport's bottom edge, so it scrolls in
        // smoothly like the surrounding text. Decode/encode lazily — the first
        // time an image scrolls into view — and rebuild only if the layout (and so
        // the target size) changed.
        if let Some(picker) = picker.filter(|_| inline_images) {
            let target = Size::new(text_area.width, img_rows);
            let mut protocols = self.protocols.borrow_mut();
            let bytes = self.image_bytes.borrow();
            for (slot, &offset) in slots.iter().zip(slot_offsets.iter()) {
                let rel = offset as i64 - i64::from(scroll);
                // Skip if the gap top is above the viewport or at/below its bottom.
                if rel < 0 || rel >= i64::from(text_area.height) {
                    continue;
                }
                let rel = rel as u16;
                let visible_rows = img_rows.min(text_area.height - rel);
                let stale = match protocols.get(&slot.url) {
                    Some((_, built)) => *built != target,
                    None => true,
                };
                if stale {
                    let Some(raw) = bytes.get(&slot.url) else {
                        continue;
                    };
                    let proto = super::images::decode_bounded(raw).and_then(|img| {
                        picker
                            .new_protocol(img, target, Resize::Fit(super::images::filter()))
                            .map_err(|e| e.to_string())
                    });
                    match proto {
                        Ok(proto) => {
                            protocols.insert(slot.url.clone(), (proto, target));
                        }
                        Err(e) => {
                            tracing::debug!(error = %e, url = %slot.url, "image encode failed");
                            continue;
                        }
                    }
                }
                if let Some((proto, _)) = protocols.get(&slot.url) {
                    let img_area = Rect::new(
                        text_area.x,
                        text_area.y + rel,
                        text_area.width,
                        visible_rows,
                    );
                    frame.render_widget(Image::new(proto).allow_clipping(true), img_area);
                }
            }
        }
        drop(slots);

        // Overlay an OSC 8 hyperlink onto every URL the paragraph painted that's
        // in view — markdown links, image/jukebox URLs, raw URLs alike. The link
        // covers the visible glyphs with the full URL as the target, so it works
        // even when a long URL wraps. Independent of graphics — any terminal.
        if hyperlinks_on {
            super::hyperlink::apply_link_targets(
                frame.buffer_mut(),
                text_area,
                scroll,
                &link_targets,
            );
        }

        // The reason field itself, windowed so a long reason keeps its caret in
        // view rather than running off the row.
        if let (Some(prompt), Some(prompt_area)) = (self.flag_prompt.as_ref(), prompt_area) {
            let field_width =
                (prompt_area.width as usize).saturating_sub(FLAG_PROMPT_LABEL.chars().count());
            let mut spans = vec![Span::styled(FLAG_PROMPT_LABEL, theme.muted_style())];
            spans.extend(
                super::input::windowed_line(&prompt.reason, prompt.cursor, field_width, theme)
                    .spans,
            );
            frame.render_widget(Paragraph::new(Line::from(spans)), prompt_area);
        }

        // Surface the jukebox keys only when there's a track to act on.
        let open_hint = if self.jukebox_url().is_some() {
            " · p play · o open"
        } else {
            ""
        };
        let cw_hint = match (self.entry.cw(), self.cw_revealed) {
            (None, _) => "",
            (Some(_), false) => " · v show post",
            (Some(_), true) => " · v hide post",
        };
        let watch_hint = if self.watching == Some(true) {
            " · w unwatch"
        } else {
            " · w watch"
        };
        let reply_hint = if self.entry.replies_disabled {
            "replies off"
        } else {
            "R reply · Q quote"
        };
        let event_hint = if self.visible_event().is_some() {
            let attend = if self.attendance.as_ref().is_some_and(|a| a.attending) {
                " · a not going"
            } else {
                " · a attend"
            };
            let list = &self.attendees;
            let who = if !list.shown {
                " · A who's going"
            } else if list.cursor.is_some() {
                " · A more"
            } else {
                " · A hide list"
            };
            format!("{attend}{who}")
        } else {
            String::new()
        };
        // A soft hint, never a gate: it says when the focused item is certainly
        // past the server's 5-minute edit window, but the key stays on offer and
        // a missing `created_at` reads as "still open".
        let edit_hint = if self.selected_reply.is_none() && self.masking_cw().is_some() {
            " · e edit (v first)"
        } else if within_edit_window(self.focused_created_at()) {
            " · e edit"
        } else {
            " · e edit (5m passed)"
        };
        let status_text = if let Some(prompt) = &self.flag_prompt {
            format!(
                "report {} · enter send · esc cancel · reason optional · {}/{MAX_FLAG_REASON}",
                prompt.target.label(),
                cs_api::text_len(&prompt.reason)
            )
        } else if self.confirming_delete {
            "really delete this post? y=yes, any other key=cancel".to_string()
        } else if self.loading_replies && self.replies.is_empty() {
            "loading replies… · esc back".to_string()
        } else if let Some(msg) = &self.error {
            format!("error: {msg} · esc back · r retry")
        } else if self.next_replies_cursor.is_some() {
            format!(
                "{} replies · scroll down for more · esc back · J/K or ↑↓ select reply · {reply_hint} · b bookmark{event_hint}{cw_hint}{open_hint}{watch_hint}{edit_hint} · F flag · d delete · r refresh",
                self.replies.len()
            )
        } else {
            format!(
                "{} replies · end · esc back · J/K or ↑↓ select reply · {reply_hint} · b bookmark{event_hint}{cw_hint}{open_hint}{watch_hint}{edit_hint} · F flag · d delete · r refresh",
                self.replies.len()
            )
        };
        let status = Paragraph::new(Line::from(Span::styled(status_text, theme.muted_style())));
        frame.render_widget(status, status_area);
    }

    /// Build the scrollable body. When `inline_images` is set, image URLs are
    /// suppressed (the image is drawn as graphics) and a blank-row gap of
    /// `img_rows` is reserved at each image's position for `render` to overlay;
    /// otherwise image URLs are surfaced as text and no gaps are reserved. Any
    /// URL in the result is made clickable by `render` via
    /// [`super::hyperlink::find_link_targets`].
    fn compose_body(&self, theme: &Theme, inline_images: bool, img_rows: u16) -> Vec<Line<'_>> {
        let mut lines = Vec::new();
        let mut slots: Vec<ImageSlot> = Vec::new();
        let image_urls = if inline_images {
            ImageUrls::Hide
        } else {
            ImageUrls::Show
        };

        // Header
        let when = self
            .entry
            .created_at
            .map(crate::config::format_absolute)
            .unwrap_or_default();
        let topics = if self.entry.topics.is_empty() {
            String::new()
        } else {
            format!(" · #{}", self.entry.topics.join(" #"))
        };
        let masked = self.masking_cw();
        // v0.3.7: lead with the entry title (when set) as a headline above the
        // author/metadata line. Skipped for None/whitespace-only titles, and
        // behind a content warning, which hides the title too (v0.9.0).
        if let Some(title) = self.entry.title.as_deref().filter(|_| masked.is_none()) {
            let title = title.trim();
            if !title.is_empty() {
                lines.push(Line::from(Span::styled(
                    title.to_string(),
                    theme.accent_style(),
                )));
            }
        }
        // v0.8.4: an entry the author has since corrected carries `editedAt`, and
        // says so next to its timestamp.
        let edited = edited_marker(self.entry.edited_at);
        lines.push(Line::from(vec![
            Span::styled(
                format!("@{}", self.entry.author_username),
                theme.accent_style(),
            ),
            Span::styled(format!(" · {when}{topics}{edited}"), theme.muted_style()),
        ]));
        lines.push(Line::from(Span::styled(
            format!(
                "{} replies · {} bookmarks{}{}{}",
                self.entry.replies_count,
                self.entry.bookmarks_count,
                if self.entry.replies_disabled {
                    " · replies off"
                } else {
                    ""
                },
                if self.entry.is_nsfw { " · NSFW" } else { "" },
                if self.watching == Some(true) {
                    " · ★ watching"
                } else {
                    ""
                }
            ),
            theme.muted_style(),
        )));
        lines.push(Line::from(""));

        // v0.9.0: behind a content warning only the warning shows. The title,
        // body, image and track stay out of the body until `v`; the replies
        // below are their own posts and are not masked.
        if let Some(cw) = masked {
            lines.push(Line::from(vec![
                Span::styled("CW: ", theme.warning_style().add_modifier(Modifier::BOLD)),
                Span::styled(cw.to_string(), theme.warning_style()),
            ]));
            lines.push(Line::from(Span::styled(
                "v to show the post",
                theme.muted_style(),
            )));
        } else {
            if let Some(cw) = self.entry.cw() {
                lines.push(Line::from(Span::styled(
                    format!("CW: {cw} · v to hide"),
                    theme.muted_style(),
                )));
                lines.push(Line::from(""));
            }

            // v0.9.8 § Events: the event leads the body, since when and where
            // are what a reader opens an event post to find out. Behind a
            // content warning it is masked with everything else.
            if let Some(event) = self.visible_event() {
                let rt = crate::config::get();
                let reader = rt.tz_configured.then_some(rt.tz_offset);
                lines.extend(super::event::detail_lines(
                    event,
                    OffsetDateTime::now_utc(),
                    reader,
                    theme,
                ));
                lines.extend(self.attendance_lines(theme));
                lines.push(Line::from(""));
            }

            // Body — rendered with pulldown-cmark (markdown + @mention highlighting).
            // When images are drawn inline, the image URL is hidden here (the graphic
            // appears in the reserved gap below); otherwise it's surfaced as text.
            // Links always surface their URL.
            // A picture that failed to arrive is a link again, not a hole.
            let post_image = self.post_image_url().filter(|u| self.drawable(u));
            let body_urls = if inline_images && post_image.is_none() {
                ImageUrls::Show
            } else {
                image_urls
            };
            for md_line in render_markdown_with(&self.entry.content, theme, body_urls) {
                lines.push(md_line);
            }

            // The post's own image (or, for a jukebox post, its cover art) drawn
            // inline right after the body it belongs to.
            if inline_images {
                if let Some(url) = post_image {
                    slots.push(ImageSlot {
                        url,
                        start_line: lines.len(),
                    });
                    for _ in 0..img_rows {
                        lines.push(Line::from(""));
                    }
                }
            }

            // Jukebox (audio) attachment — usually a YouTube link. We can't stream it
            // inline, but keep the track card and link visible rather than dropping
            // the whole attachment with the rest of the non-text content.
            let audio = super::audio::audio_lines(&self.entry.attachments, theme);
            if !audio.is_empty() {
                lines.push(Line::from(""));
                lines.extend(audio);
            }
        }

        // Replies separator
        if !self.replies.is_empty() || self.loading_replies {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "─── replies ───",
                theme.muted_style(),
            )));
            lines.push(Line::from(""));
        }

        // Replies
        let mut reply_starts = Vec::with_capacity(self.replies.len());
        for (i, reply) in self.replies.iter().enumerate() {
            reply_starts.push(lines.len());
            let highlight = self
                .highlight_reply_id
                .as_deref()
                .is_some_and(|id| id == reply.reply_id);
            let selected = self.selected_reply == Some(i);
            let style = if highlight {
                theme.accent_style()
            } else {
                theme.base()
            };
            let when = reply
                .created_at
                .map(crate::config::format_absolute)
                .unwrap_or_default();
            let parent = if reply.parent_reply_id.is_some() {
                " · ↪"
            } else {
                ""
            };
            let edited = edited_marker(reply.edited_at);
            // The selected reply's header is marked to match the list style:
            // `fill` tints it with the selection background, `bar` reverse-videos
            // it (the older look).
            let author_style = if selected {
                match crate::config::get().selection {
                    crate::config::SelectionStyle::Fill => theme.selection_style(),
                    crate::config::SelectionStyle::Bar => {
                        theme.accent_style().add_modifier(Modifier::REVERSED)
                    }
                }
            } else {
                theme.accent_style()
            };
            lines.push(Line::from(vec![
                Span::styled(format!("@{}", reply.author_username), author_style),
                Span::styled(format!(" · {when}{parent}{edited}"), theme.muted_style()),
            ]));
            // Reply body — markdown-rendered. Highlight overrides via the loop below.
            // As for the post, a picture that failed to arrive keeps its link.
            let reply_image = reply_image_urls(reply)
                .into_iter()
                .next()
                .filter(|u| self.drawable(u));
            let reply_urls = if inline_images && reply_image.is_none() {
                ImageUrls::Show
            } else {
                image_urls
            };
            for md_line in render_markdown_with(&reply.content, theme, reply_urls) {
                if highlight {
                    let restyled: Vec<Span<'_>> = md_line
                        .spans
                        .iter()
                        .map(|s| Span::styled(s.content.to_string(), style))
                        .collect();
                    lines.push(Line::from(restyled));
                } else {
                    lines.push(md_line);
                }
            }
            // The reply's own image, drawn inline right after its text.
            if inline_images {
                if let Some(url) = reply_image {
                    slots.push(ImageSlot {
                        url,
                        start_line: lines.len(),
                    });
                    for _ in 0..img_rows {
                        lines.push(Line::from(""));
                    }
                }
            }
            // A jukebox link on the reply gets the same treatment as the post body.
            for audio_line in super::audio::audio_lines(&reply.attachments, theme) {
                lines.push(audio_line);
            }
            lines.push(Line::from(""));
        }

        if self.loading_replies && !self.replies.is_empty() {
            lines.push(Line::from(Span::styled(
                "loading more replies…",
                theme.accent_style(),
            )));
        }

        *self.reply_starts.borrow_mut() = reply_starts;
        *self.image_slots.borrow_mut() = slots;
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEventKind, KeyEventState};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::empty(),
            kind: KeyEventKind::Press,
            state: KeyEventState::empty(),
        }
    }

    fn entry(post_id: &str) -> Entry {
        Entry {
            post_id: post_id.into(),
            author_id: "a".into(),
            author_username: "alice".into(),
            content: "hello\nworld".into(),
            title: None,
            slug: None,
            topics: vec!["music".into()],
            replies_count: 0,
            bookmarks_count: 0,
            is_public: false,
            is_nsfw: false,
            attachments: vec![],
            created_at: None,
            edited_at: None,
            deleted: false,
            ..Default::default()
        }
    }

    fn reply(reply_id: &str, post_id: &str) -> Reply {
        Reply {
            reply_id: reply_id.into(),
            post_id: post_id.into(),
            author_id: "b".into(),
            author_username: "bob".into(),
            content: format!("reply {reply_id}"),
            parent_reply_id: None,
            attachments: vec![],
            created_at: None,
            edited_at: None,
            deleted: false,
        }
    }

    #[test]
    fn j_k_select_replies_and_b_bookmarks_the_selection() {
        let mut s = PostDetailScreen::new(entry("p1"));
        s.apply_replies_initial(Ok((vec![reply("r1", "p1"), reply("r2", "p1")], None)));

        // No selection → b bookmarks the post.
        assert_eq!(
            s.handle_key(key(KeyCode::Char('b'))),
            PostDetailIntent::Bookmark
        );

        // J selects the first reply; b bookmarks it.
        s.handle_key(key(KeyCode::Char('J')));
        assert_eq!(s.selected_reply, Some(0));
        assert_eq!(
            s.handle_key(key(KeyCode::Char('b'))),
            PostDetailIntent::BookmarkReply {
                reply_id: "r1".into()
            }
        );

        // J advances, K retreats; selection clamps at the ends.
        s.handle_key(key(KeyCode::Char('J')));
        assert_eq!(s.selected_reply, Some(1));
        s.handle_key(key(KeyCode::Char('J')));
        assert_eq!(s.selected_reply, Some(1), "stays on the last reply");
        s.handle_key(key(KeyCode::Char('K')));
        assert_eq!(s.selected_reply, Some(0));

        // A fresh reply page clears the selection.
        s.apply_replies_initial(Ok((vec![reply("r1", "p1")], None)));
        assert_eq!(s.selected_reply, None);
    }

    #[test]
    fn w_toggles_watch_at_thread_level_even_with_a_reply_selected() {
        let mut s = PostDetailScreen::new(entry("p1"));
        s.apply_replies_initial(Ok((vec![reply("r1", "p1")], None)));

        // No selection → w is a thread-level toggle.
        assert_eq!(
            s.handle_key(key(KeyCode::Char('w'))),
            PostDetailIntent::ToggleWatch
        );

        // Selecting a reply doesn't retarget w (unlike b, which targets the reply).
        s.handle_key(key(KeyCode::Char('J')));
        assert_eq!(s.selected_reply, Some(0));
        assert_eq!(
            s.handle_key(key(KeyCode::Char('w'))),
            PostDetailIntent::ToggleWatch
        );
    }

    #[test]
    fn watching_indicator_shows_only_when_watching() {
        let mut s = PostDetailScreen::new(entry("p1"));
        // Unknown state: no indicator.
        assert!(!body_text(&s).iter().any(|l| l.contains("watching")));
        // Watching: the meta line gains the indicator.
        s.set_watching(true);
        assert!(body_text(&s).iter().any(|l| l.contains("★ watching")));
        // Not watching: indicator hidden again.
        s.set_watching(false);
        assert!(!body_text(&s).iter().any(|l| l.contains("watching")));
    }

    /// Flatten the body into per-line strings. `inline_images` mirrors the render
    /// path: when set, image URLs are suppressed (the graphic is drawn in a gap);
    /// when clear, image URLs are surfaced as text.
    fn body_text_mode(s: &PostDetailScreen, inline_images: bool) -> Vec<String> {
        let theme = Theme::cyber();
        let img_rows = if inline_images { 6 } else { 0 };
        s.compose_body(&theme, inline_images, img_rows)
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|sp| sp.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    }

    /// Text-mode body (no inline graphics) — the common case for the assertions
    /// here that only inspect text.
    fn body_text(s: &PostDetailScreen) -> Vec<String> {
        body_text_mode(s, false)
    }

    fn image_attachment(src: &str) -> cs_api::Attachment {
        cs_api::Attachment::Image {
            src: src.into(),
            width: 0,
            height: 0,
        }
    }

    #[test]
    fn all_image_urls_lists_post_then_each_replys_first_image() {
        let mut e = entry("p1");
        e.attachments = vec![image_attachment("https://x/post.png")];
        let r0 = reply("r0", "p1"); // no image
        let mut r1 = reply("r1", "p1");
        r1.attachments = vec![image_attachment("https://x/reply.png")];
        let mut s = PostDetailScreen::new(e);
        s.apply_replies_initial(Ok((vec![r0, r1], None)));

        // Post image first, then each reply that has one — in body order. The
        // image-less reply contributes nothing.
        assert_eq!(
            s.all_image_urls(),
            vec!["https://x/post.png", "https://x/reply.png"]
        );
    }

    #[test]
    fn reply_image_renders_inline_so_its_url_is_hidden() {
        // With graphics on, the reply's image is drawn in a reserved gap, so its
        // URL is suppressed; a blank-row gap is reserved for the overlay.
        let mut s = PostDetailScreen::new(entry("p1"));
        let mut r = reply("r1", "p1");
        r.content = "look ![a cat](https://x/cat.png)".into();
        s.apply_replies_initial(Ok((vec![r], None)));
        let body = body_text_mode(&s, true).join("\n");
        assert!(body.contains("[image: a cat]"), "alt tag shown: {body:?}");
        assert!(
            !body.contains("https://x/cat.png"),
            "image drawn inline, url hidden: {body:?}"
        );
        // A slot was recorded for the inline image overlay.
        assert_eq!(s.image_slots.borrow().len(), 1, "one inline image reserved");
    }

    #[test]
    fn reply_image_url_is_surfaced_when_graphics_are_off() {
        // No graphics (terminal can't, or `i` toggled off): the image isn't drawn,
        // so its URL is surfaced as text instead and no gap is reserved.
        let mut s = PostDetailScreen::new(entry("p1"));
        let mut r = reply("r1", "p1");
        r.content = "look ![a cat](https://x/cat.png)".into();
        s.apply_replies_initial(Ok((vec![r], None)));
        let body = body_text_mode(&s, false).join("\n");
        assert!(body.contains("[image: a cat]"), "alt tag shown: {body:?}");
        assert!(
            body.contains("https://x/cat.png"),
            "image url surfaced as text: {body:?}"
        );
        assert!(s.image_slots.borrow().is_empty(), "no gap reserved");
    }

    #[test]
    fn a_post_image_that_failed_shows_its_link_and_reserves_no_gap() {
        let mut e = entry("p1");
        e.content = "hero ![a cat](https://x/cat.png)".into();
        let s = PostDetailScreen::new(e);
        s.note_image_failed("https://x/cat.png");
        let body = body_text_mode(&s, true).join("\n");
        assert!(
            body.contains("https://x/cat.png"),
            "the link is back: {body:?}"
        );
        assert!(s.image_slots.borrow().is_empty(), "no blank band reserved");
    }

    #[test]
    fn a_reply_image_that_failed_shows_its_link_and_reserves_no_gap() {
        let mut s = PostDetailScreen::new(entry("p1"));
        let mut r = reply("r1", "p1");
        r.content = "look ![a dog](https://x/dog.png)".into();
        s.apply_replies_initial(Ok((vec![r], None)));
        s.note_image_failed("https://x/dog.png");
        let body = body_text_mode(&s, true).join("\n");
        assert!(body.contains("https://x/dog.png"), "{body:?}");
        assert!(s.image_slots.borrow().is_empty());
    }

    #[test]
    fn post_image_url_is_hidden_when_drawn_inline() {
        let mut e = entry("p1");
        e.content = "hero ![a cat](https://x/cat.png)".into();
        let s = PostDetailScreen::new(e);
        let body = body_text_mode(&s, true).join("\n");
        assert!(body.contains("[image: a cat]"), "alt tag shown: {body:?}");
        assert!(
            !body.contains("https://x/cat.png"),
            "post image url hidden (the image is drawn): {body:?}"
        );
    }

    #[test]
    fn image_bytes_cache_and_request_dedup() {
        let s = PostDetailScreen::new(entry("p1"));
        assert!(!s.has_image_bytes("https://x/a.png"));
        s.cache_image_bytes("https://x/a.png".into(), vec![1, 2, 3]);
        assert!(s.has_image_bytes("https://x/a.png"));
        assert!(!s.has_image_bytes("https://x/other.png"));

        // mark_requested returns true only the first time, so exactly one fetch
        // is spawned per URL.
        assert!(s.mark_requested("https://x/a.png".into()), "first request");
        assert!(
            !s.mark_requested("https://x/a.png".into()),
            "second request is a no-op"
        );
    }

    /// A tiny valid PNG so `render`'s lazy decode succeeds.
    fn tiny_png() -> Vec<u8> {
        let buf = image::ImageBuffer::from_pixel(2, 2, image::Rgba([10u8, 20, 30, 255]));
        let mut cur = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(buf)
            .write_to(&mut cur, image::ImageFormat::Png)
            .expect("encode png");
        cur.into_inner()
    }

    #[test]
    fn inline_image_is_decoded_and_overlaid_once_in_view() {
        let mut s = PostDetailScreen::new(entry("p1"));
        let mut r = reply("r1", "p1");
        r.attachments = vec![image_attachment("https://x/cat.png")];
        s.apply_replies_initial(Ok((vec![r], None)));
        s.cache_image_bytes("https://x/cat.png".into(), tiny_png());

        let picker = Picker::halfblocks();
        let backend = ratatui::backend::TestBackend::new(40, 40);
        let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
        terminal
            .draw(|f| s.render(f, f.area(), &Theme::cyber(), true, Some(&picker)))
            .expect("draw");

        // The reply's gap is near the top and fully in view, so render decoded the
        // cached bytes and cached a ready protocol — the heart of the inline path.
        assert!(
            s.protocols.borrow().contains_key("https://x/cat.png"),
            "inline image decoded and cached for overlay"
        );
    }

    #[test]
    fn inline_image_is_clipped_not_shrunk_when_partly_off_screen() {
        // A tall image, so its fitted height exceeds the room left at the bottom
        // of the viewport and it must be clipped rather than resized.
        let buf = image::ImageBuffer::from_pixel(120, 600, image::Rgba([80u8, 160, 240, 255]));
        let mut cur = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(buf)
            .write_to(&mut cur, image::ImageFormat::Png)
            .expect("encode png");
        let png = cur.into_inner();

        let mut s = PostDetailScreen::new(entry("p1"));
        let mut r = reply("r1", "p1");
        r.content = "photo:".into();
        r.attachments = vec![image_attachment("https://x/cat.png")];
        s.apply_replies_initial(Ok((vec![r], None)));
        s.cache_image_bytes("https://x/cat.png".into(), png);
        let picker = Picker::halfblocks();

        // The drawn image's (width, height) in cells — image cells are the only
        // ones with a non-default background (halfblocks paint).
        let measure = |s: &mut PostDetailScreen, scroll: u16| -> (u16, u16) {
            s.scroll = scroll;
            let backend = ratatui::backend::TestBackend::new(40, 20);
            let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
            terminal
                .draw(|f| s.render(f, f.area(), &Theme::cyber(), true, Some(&picker)))
                .expect("draw");
            let buf = terminal.backend().buffer();
            let (mut width, mut height) = (0u16, 0u16);
            for y in 0..buf.area.height {
                let row_w = (0..buf.area.width)
                    .filter(|&x| buf[(x, y)].bg != ratatui::style::Color::Reset)
                    .count() as u16;
                if row_w > 0 {
                    height += 1;
                    width = width.max(row_w);
                }
            }
            (width, height)
        };

        let (w_clipped, h_clipped) = measure(&mut s, 0); // gap near the viewport bottom
        let (w_full, h_full) = measure(&mut s, 4); // scrolled so the gap fully fits
        assert!(w_full > 0 && h_full > 0, "image renders when fully in view");
        assert_eq!(
            w_clipped, w_full,
            "width is identical at both scrolls — the image is clipped, not resized"
        );
        assert!(
            h_clipped < h_full,
            "the partly-off-screen image shows fewer rows (clipped): {h_clipped} vs {h_full}"
        );
    }

    #[test]
    fn off_screen_inline_image_is_not_decoded_until_scrolled_into_view() {
        // Many image-less replies push the only image-bearing reply far down.
        let mut replies: Vec<Reply> = (0..30).map(|i| reply(&format!("r{i}"), "p1")).collect();
        let mut last = reply("rlast", "p1");
        last.attachments = vec![image_attachment("https://x/cat.png")];
        replies.push(last);
        let mut s = PostDetailScreen::new(entry("p1"));
        s.apply_replies_initial(Ok((replies, None)));
        s.cache_image_bytes("https://x/cat.png".into(), tiny_png());
        // Scroll stays at 0 — the trailing image is well below the viewport.

        let picker = Picker::halfblocks();
        let backend = ratatui::backend::TestBackend::new(40, 12);
        let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
        terminal
            .draw(|f| s.render(f, f.area(), &Theme::cyber(), true, Some(&picker)))
            .expect("draw");

        assert!(
            !s.protocols.borrow().contains_key("https://x/cat.png"),
            "an off-screen image must not be decoded until it scrolls into view"
        );
    }

    #[test]
    fn images_disabled_reserves_no_gap_and_decodes_nothing() {
        // With `images_on = false`, the body is plain text: no gap, no decode.
        let mut s = PostDetailScreen::new(entry("p1"));
        let mut r = reply("r1", "p1");
        r.attachments = vec![image_attachment("https://x/cat.png")];
        s.apply_replies_initial(Ok((vec![r], None)));
        s.cache_image_bytes("https://x/cat.png".into(), tiny_png());

        let picker = Picker::halfblocks();
        let backend = ratatui::backend::TestBackend::new(40, 40);
        let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
        terminal
            .draw(|f| s.render(f, f.area(), &Theme::cyber(), false, Some(&picker)))
            .expect("draw");

        assert!(
            s.image_slots.borrow().is_empty(),
            "no gap reserved when off"
        );
        assert!(
            s.protocols.borrow().is_empty(),
            "nothing decoded when images are off"
        );
    }

    #[test]
    fn render_overlays_an_osc8_hyperlink_on_a_surfaced_url() {
        // A post body with a markdown link surfaces its URL on its own row; the
        // render overlay turns that row into a clickable OSC 8 hyperlink (the
        // first cell carries the open+text+close sequence). Width is wide enough
        // that the URL doesn't wrap. Hyperlinks default on in the test config.
        let mut e = entry("p1");
        e.content = "see [the site](https://x.example/page)".into();
        let s = PostDetailScreen::new(e);

        let backend = ratatui::backend::TestBackend::new(60, 20);
        let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
        terminal
            .draw(|f| s.render(f, f.area(), &Theme::cyber(), false, None))
            .expect("draw");

        // A buffer cell carries the OSC 8 open sequence targeting the full URL.
        let buf = terminal.backend().buffer();
        let mut linked = false;
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                if buf[(x, y)]
                    .symbol()
                    .contains("\u{1b}]8;;https://x.example/page\u{1b}\\")
                {
                    linked = true;
                }
            }
        }
        assert!(linked, "the URL row is wrapped in an OSC 8 hyperlink");
    }

    #[test]
    fn compose_body_leads_with_title_when_present() {
        let mut e = entry("p1");
        e.title = Some("Headline Here".into());
        let lines = body_text(&PostDetailScreen::new(e));
        assert_eq!(lines[0], "Headline Here", "title should be the first line");
    }

    #[test]
    fn compose_body_renders_jukebox_link_and_metadata() {
        let mut e = entry("p1");
        e.attachments = vec![cs_api::Attachment::Audio {
            src: "https://www.youtube.com/watch?v=abc".into(),
            origin: "youtube".into(),
            artist: "Art of Noise".into(),
            title: "Paranoimia".into(),
            genre: "electronic".into(),
            cover: None,
        }];
        let lines = body_text(&PostDetailScreen::new(e)).join("\n");
        assert!(lines.contains("♪ Paranoimia"), "track title: {lines:?}");
        assert!(lines.contains("Art of Noise"), "artist: {lines:?}");
        assert!(
            lines.contains("https://www.youtube.com/watch?v=abc"),
            "the jukebox link must be retained in the post body: {lines:?}"
        );
    }

    // ---- events and replies-off (v0.9.8) -----------------------------------

    fn event_entry() -> Entry {
        let mut e = entry("p1");
        e.topics.push(EVENTS_TOPIC.into());
        e.event = Some(cs_api::Event {
            title: "Listening party".into(),
            location: Some("cIRC #music".into()),
            link: Some("https://example.com/party".into()),
            start_at: OffsetDateTime::now_utc() + time::Duration::days(3),
            end_at: None,
            utc_offset_minutes: 0,
        });
        e
    }

    fn status(attending: bool, open: bool, count: u32) -> Attendance {
        Attendance {
            post_id: "p1".into(),
            attending,
            attendees_count: count,
            open,
        }
    }

    #[test]
    fn an_event_leads_the_body() {
        let s = PostDetailScreen::new(event_entry());
        let body = body_text(&s);
        let event = body
            .iter()
            .position(|l| l.contains("◆ event  Listening party"));
        let text = body.iter().position(|l| l.contains("hello"));
        assert!(event.is_some() && event < text, "{body:?}");
        assert!(body.iter().any(|l| l.contains("where  cIRC #music")));
        assert!(body.iter().any(|l| l.contains("checking who's going")));
    }

    #[test]
    fn a_content_warning_masks_the_event_and_its_keys() {
        let mut e = event_entry();
        e.content_warning = Some("spoilers".into());
        let mut s = PostDetailScreen::new(e);
        assert!(!body_text(&s).iter().any(|l| l.contains("Listening party")));
        assert!(matches!(
            s.handle_key(key(KeyCode::Char('a'))),
            PostDetailIntent::Warn(_)
        ));
        assert_eq!(
            s.handle_key(key(KeyCode::Char('A'))),
            PostDetailIntent::None
        );
        s.handle_key(key(KeyCode::Char('v')));
        assert!(body_text(&s).iter().any(|l| l.contains("Listening party")));
    }

    #[test]
    fn a_attends_and_then_stops_attending() {
        let mut s = PostDetailScreen::new(event_entry());
        assert_eq!(
            s.handle_key(key(KeyCode::Char('a'))),
            PostDetailIntent::SetAttending {
                post_id: "p1".into(),
                attend: true
            }
        );
        assert_eq!(
            s.handle_key(key(KeyCode::Char('a'))),
            PostDetailIntent::None,
            "one request at a time"
        );
        s.apply_attendance(Ok(status(true, true, 4)));
        assert!(body_text(&s)
            .iter()
            .any(|l| l.contains("4 going · you're going")));
        assert_eq!(
            s.handle_key(key(KeyCode::Char('a'))),
            PostDetailIntent::SetAttending {
                post_id: "p1".into(),
                attend: false
            }
        );
    }

    #[test]
    fn a_closed_event_can_be_left_but_not_joined() {
        let mut s = PostDetailScreen::new(event_entry());
        s.apply_attendance(Ok(status(false, false, 9)));
        assert!(matches!(
            s.handle_key(key(KeyCode::Char('a'))),
            PostDetailIntent::Warn(m) if m.contains("closed")
        ));
        s.apply_attendance(Ok(status(true, false, 9)));
        assert!(matches!(
            s.handle_key(key(KeyCode::Char('a'))),
            PostDetailIntent::SetAttending { attend: false, .. }
        ));
    }

    #[test]
    fn a_post_without_an_event_ignores_the_event_keys() {
        let mut s = PostDetailScreen::new(entry("p1"));
        assert_eq!(
            s.handle_key(key(KeyCode::Char('a'))),
            PostDetailIntent::None
        );
        assert_eq!(
            s.handle_key(key(KeyCode::Char('A'))),
            PostDetailIntent::None
        );
        assert!(!body_text(&s).iter().any(|l| l.contains("going")));
    }

    #[test]
    fn capital_a_shows_pages_and_hides_the_attendees() {
        let mut s = PostDetailScreen::new(event_entry());
        assert_eq!(
            s.handle_key(key(KeyCode::Char('A'))),
            PostDetailIntent::LoadAttendees {
                post_id: "p1".into(),
                cursor: None
            }
        );
        let who = |name: &str| Attendee {
            user_id: name.into(),
            username: name.into(),
            created_at: None,
        };
        s.apply_attendees(
            Ok((vec![who("bob"), who("carol")], Some("carol".into()))),
            false,
        );
        assert!(body_text(&s)
            .iter()
            .any(|l| l.contains("going  @bob, @carol … (A for more)")));
        assert_eq!(
            s.handle_key(key(KeyCode::Char('A'))),
            PostDetailIntent::LoadAttendees {
                post_id: "p1".into(),
                cursor: Some("carol".into())
            }
        );
        s.apply_attendees(Ok((vec![who("dave")], None)), true);
        assert!(body_text(&s)
            .iter()
            .any(|l| l.contains("@bob, @carol, @dave")));
        assert_eq!(
            s.handle_key(key(KeyCode::Char('A'))),
            PostDetailIntent::None
        );
        assert!(!body_text(&s).iter().any(|l| l.contains("@dave")), "hidden");
        // Shown again from what is already loaded, with no refetch.
        assert_eq!(
            s.handle_key(key(KeyCode::Char('A'))),
            PostDetailIntent::None
        );
        assert!(body_text(&s).iter().any(|l| l.contains("@dave")));
    }

    #[test]
    fn going_or_leaving_reloads_a_list_on_screen() {
        let mut s = PostDetailScreen::new(event_entry());
        s.apply_attendance(Ok(status(false, true, 1)));
        s.handle_key(key(KeyCode::Char('A')));
        s.apply_attendees(Ok((vec![], None)), false);
        assert!(body_text(&s).iter().any(|l| l.contains("nobody yet")));
        assert!(
            s.apply_attendance(Ok(status(true, true, 2))),
            "the list is stale once the reader joins it"
        );
        assert!(s.attendees.loading && s.attendees.shown);
    }

    #[test]
    fn a_changed_event_asks_for_attendance_again() {
        let mut s = PostDetailScreen::new(event_entry());
        s.apply_attendance(Ok(status(false, false, 3)));
        let mut moved = event_entry().event.unwrap();
        moved.start_at += time::Duration::days(1);
        assert!(s.apply_entry_edit(&EntryEdit {
            event: Patch::Set(moved),
            ..Default::default()
        }));
        assert!(s.attendance.is_none(), "closed may no longer be true");
        assert!(!s.apply_entry_edit(&EntryEdit {
            content: Some("x".into()),
            ..Default::default()
        }));

        // A re-read that brings an event the screen did not have asks too.
        let mut plain = PostDetailScreen::new(entry("p1"));
        let with_event = event_entry();
        assert!(plain.replace_entry(with_event.clone()));
        assert!(!plain.replace_entry(with_event), "the same event again");
    }

    #[test]
    fn replies_off_hides_reply_and_quote() {
        let mut e = entry("p1");
        e.replies_disabled = true;
        let mut s = PostDetailScreen::new(e);
        for c in ['R', 'Q'] {
            assert!(matches!(
                s.handle_key(key(KeyCode::Char(c))),
                PostDetailIntent::Warn(m) if m.contains("turned off")
            ));
        }
        assert!(body_text(&s).iter().any(|l| l.contains("replies off")));
    }

    #[test]
    fn an_edit_keeps_the_event_and_its_topic_in_step() {
        let mut s = PostDetailScreen::new(event_entry());
        s.apply_entry_edit(&EntryEdit {
            event: Patch::Clear,
            ..Default::default()
        });
        assert!(s.entry.event.is_none());
        assert!(!s.entry.topics.iter().any(|t| t == EVENTS_TOPIC));

        let event = event_entry().event.unwrap();
        s.apply_entry_edit(&EntryEdit {
            event: Patch::Set(event.clone()),
            ..Default::default()
        });
        assert_eq!(s.entry.event, Some(event));
        assert!(s.entry.topics.iter().any(|t| t == EVENTS_TOPIC));

        // A topics-only edit never carries `events`, and must not lose it.
        s.apply_entry_edit(&EntryEdit {
            topics: Some(vec!["art".into()]),
            ..Default::default()
        });
        assert_eq!(s.entry.topics, vec!["art", EVENTS_TOPIC]);
    }

    fn warned_entry() -> Entry {
        let mut e = entry("p1");
        e.title = Some("Headline Here".into());
        e.content = "the hidden body".into();
        e.content_warning = Some("spiders".into());
        e.attachments = vec![jukebox("https://youtu.be/abc")];
        e
    }

    #[test]
    fn a_content_warning_masks_the_title_body_and_track() {
        let s = PostDetailScreen::new(warned_entry());
        let body = body_text(&s).join("\n");
        assert!(body.contains("CW: spiders"), "{body}");
        assert!(body.contains("v to show the post"), "{body}");
        assert!(!body.contains("Headline Here"), "title hidden: {body}");
        assert!(!body.contains("the hidden body"), "body hidden: {body}");
        assert!(!body.contains("Paranoimia"), "track hidden: {body}");
        assert!(!body.contains("youtu.be"), "track link hidden: {body}");
        // The author line still says whose post it is.
        assert!(body.contains("@alice"), "{body}");
    }

    #[test]
    fn a_masked_post_neither_fetches_its_image_nor_offers_its_track() {
        let mut e = warned_entry();
        e.attachments = vec![image_attachment("https://x/post.png")];
        let mut s = PostDetailScreen::new(e);
        assert!(s.all_image_urls().is_empty(), "nothing fetched behind a CW");

        let mut s2 = PostDetailScreen::new(warned_entry());
        assert_eq!(
            s2.handle_key(key(KeyCode::Char('o'))),
            PostDetailIntent::None
        );
        assert_eq!(
            s2.handle_key(key(KeyCode::Char('p'))),
            PostDetailIntent::PlayJukebox(None)
        );

        s.handle_key(key(KeyCode::Char('v')));
        assert_eq!(s.all_image_urls(), vec!["https://x/post.png".to_string()]);
    }

    #[test]
    fn v_reveals_a_warned_post_and_hides_it_again() {
        let mut s = PostDetailScreen::new(warned_entry());
        // The intent is what makes the app fetch the image nothing fetched
        // while the post was masked.
        assert_eq!(
            s.handle_key(key(KeyCode::Char('v'))),
            PostDetailIntent::ContentWarningToggled
        );
        let body = body_text(&s).join("\n");
        assert!(body.contains("Headline Here"), "{body}");
        assert!(body.contains("the hidden body"), "{body}");
        assert!(body.contains("Paranoimia"), "{body}");
        assert!(body.contains("CW: spiders · v to hide"), "{body}");
        assert_eq!(
            s.handle_key(key(KeyCode::Char('o'))),
            PostDetailIntent::OpenUrl("https://youtu.be/abc".into())
        );

        s.handle_key(key(KeyCode::Char('v')));
        assert!(!body_text(&s).join("\n").contains("the hidden body"));
    }

    #[test]
    fn a_second_n_waits_for_the_page_already_on_its_way() {
        let mut s = PostDetailScreen::new(entry("p1"));
        s.apply_replies_initial(Ok((vec![reply("r1", "p1")], Some("c1".into()))));
        assert_eq!(
            s.handle_key(key(KeyCode::Char('n'))),
            PostDetailIntent::LoadMoreReplies
        );
        assert_ne!(
            s.handle_key(key(KeyCode::Char('n'))),
            PostDetailIntent::LoadMoreReplies
        );
    }

    #[test]
    fn d_with_a_reply_selected_never_deletes_the_post() {
        let mut s = PostDetailScreen::new(entry("p1"));
        s.apply_replies_initial(Ok((vec![reply("r1", "p1")], None)));
        s.handle_key(key(KeyCode::Char('J')));
        assert_eq!(s.selected_reply, Some(0));
        let intent = s.handle_key(key(KeyCode::Char('d')));
        assert!(matches!(intent, PostDetailIntent::Warn(_)), "{intent:?}");
        assert!(!s.confirming_delete, "no delete was armed");
        // With the post itself selected, `d` arms the delete as before.
        s.handle_key(key(KeyCode::Char('K')));
        assert_eq!(s.selected_reply, None);
        assert_ne!(
            s.handle_key(key(KeyCode::Char('d'))),
            PostDetailIntent::Warn(String::new())
        );
    }

    #[test]
    fn e_waits_for_a_reveal_and_q_quotes_only_the_warning() {
        let mut s = PostDetailScreen::new(warned_entry());
        assert_eq!(
            s.handle_key(key(KeyCode::Char('e'))),
            PostDetailIntent::None,
            "the edit flow would open on the hidden body"
        );
        assert_eq!(s.quote_text(), "CW: spiders");

        s.handle_key(key(KeyCode::Char('v')));
        assert!(matches!(
            s.handle_key(key(KeyCode::Char('e'))),
            PostDetailIntent::EditEntry { .. }
        ));
        assert_eq!(s.quote_text(), "the hidden body");
    }

    #[test]
    fn a_post_without_a_warning_shows_no_cw_line() {
        let mut s = PostDetailScreen::new(entry("p1"));
        assert!(!body_text(&s).join("\n").contains("CW:"));
        // `v` is not bound without a warning, so it does nothing.
        assert_eq!(
            s.handle_key(key(KeyCode::Char('v'))),
            PostDetailIntent::None
        );
    }

    #[test]
    fn an_edit_that_adds_or_removes_a_warning_lands_on_screen() {
        let mut s = PostDetailScreen::new(entry("p1"));
        s.apply_entry_edit(&EntryEdit {
            content_warning: Some("eye strain".into()),
            ..Default::default()
        });
        assert_eq!(s.entry.cw(), Some("eye strain"));
        s.apply_entry_edit(&EntryEdit {
            content_warning: Some(String::new()),
            ..Default::default()
        });
        assert_eq!(s.entry.cw(), None, "the removal clears the mask");
    }

    #[test]
    fn compose_body_omits_title_when_none() {
        let lines = body_text(&PostDetailScreen::new(entry("p1"))); // title: None
        assert!(
            lines[0].starts_with("@alice"),
            "without a title the first line is the author header, got {:?}",
            lines[0]
        );
    }

    #[test]
    fn new_starts_loading_replies() {
        let s = PostDetailScreen::new(entry("p1"));
        assert!(s.loading_replies);
        assert!(s.replies.is_empty());
        assert_eq!(s.scroll, 0);
    }

    #[test]
    fn backspace_emits_back() {
        let mut s = PostDetailScreen::new(entry("p1"));
        assert_eq!(
            s.handle_key(key(KeyCode::Backspace)),
            PostDetailIntent::Back
        );
    }

    #[test]
    fn r_plain_reply_and_q_quote_reply_are_distinct() {
        let mut s = PostDetailScreen::new(entry("p1"));
        assert_eq!(
            s.handle_key(key(KeyCode::Char('R'))),
            PostDetailIntent::Reply
        );
        assert_eq!(
            s.handle_key(key(KeyCode::Char('Q'))),
            PostDetailIntent::QuoteReply
        );
    }

    fn jukebox(src: &str) -> cs_api::Attachment {
        cs_api::Attachment::Audio {
            src: src.into(),
            origin: "youtube".into(),
            artist: "Art of Noise".into(),
            title: "Paranoimia".into(),
            genre: "electronic".into(),
            cover: None,
        }
    }

    #[test]
    fn o_opens_the_post_jukebox_link() {
        let mut e = entry("p1");
        e.attachments = vec![jukebox("https://youtu.be/abc")];
        let mut s = PostDetailScreen::new(e);
        assert_eq!(
            s.handle_key(key(KeyCode::Char('o'))),
            PostDetailIntent::OpenUrl("https://youtu.be/abc".into())
        );
    }

    #[test]
    fn o_is_a_noop_without_a_jukebox_link() {
        let mut s = PostDetailScreen::new(entry("p1")); // no attachments
        assert_eq!(
            s.handle_key(key(KeyCode::Char('o'))),
            PostDetailIntent::None
        );
    }

    #[test]
    fn o_prefers_the_selected_replys_jukebox_link() {
        let mut e = entry("p1");
        e.attachments = vec![jukebox("https://youtu.be/post")];
        let mut s = PostDetailScreen::new(e);
        let mut r = reply("r1", "p1");
        r.attachments = vec![jukebox("https://youtu.be/reply")];
        s.apply_replies_initial(Ok((vec![r], None)));

        // No selection → opens the post's link.
        assert_eq!(
            s.handle_key(key(KeyCode::Char('o'))),
            PostDetailIntent::OpenUrl("https://youtu.be/post".into())
        );
        // Select the reply → opens the reply's link instead.
        s.handle_key(key(KeyCode::Char('J')));
        assert_eq!(
            s.handle_key(key(KeyCode::Char('o'))),
            PostDetailIntent::OpenUrl("https://youtu.be/reply".into())
        );
    }

    #[test]
    fn p_plays_the_post_jukebox_track() {
        let mut e = entry("p1");
        e.attachments = vec![jukebox("https://youtu.be/abc")];
        let mut s = PostDetailScreen::new(e);
        match s.handle_key(key(KeyCode::Char('p'))) {
            PostDetailIntent::PlayJukebox(Some(t)) => {
                assert_eq!(t.url, "https://youtu.be/abc");
                assert_eq!(t.title, "Paranoimia");
            }
            other => panic!("expected PlayJukebox(Some), got {other:?}"),
        }
    }

    #[test]
    fn p_without_a_jukebox_yields_play_none() {
        let mut s = PostDetailScreen::new(entry("p1")); // no attachments
        assert_eq!(
            s.handle_key(key(KeyCode::Char('p'))),
            PostDetailIntent::PlayJukebox(None)
        );
    }

    #[test]
    fn b_emits_bookmark() {
        let mut s = PostDetailScreen::new(entry("p1"));
        assert_eq!(
            s.handle_key(key(KeyCode::Char('b'))),
            PostDetailIntent::Bookmark
        );
    }

    #[test]
    fn j_and_k_adjust_scroll_bounded() {
        let mut s = PostDetailScreen::new(entry("p1"));
        s.max_scroll.set(100); // normally set by render
        s.handle_key(key(KeyCode::Char('j')));
        s.handle_key(key(KeyCode::Char('j')));
        assert_eq!(s.scroll, 2);
        s.handle_key(key(KeyCode::Char('k')));
        assert_eq!(s.scroll, 1);
        s.handle_key(key(KeyCode::Char('k')));
        s.handle_key(key(KeyCode::Char('k')));
        assert_eq!(s.scroll, 0);
    }

    #[test]
    fn j_does_not_scroll_past_max() {
        // The infinite-downward-scroll bug: scroll must clamp to max_scroll.
        let mut s = PostDetailScreen::new(entry("p1"));
        s.max_scroll.set(3);
        for _ in 0..10 {
            s.handle_key(key(KeyCode::Char('j')));
        }
        assert_eq!(s.scroll, 3, "scroll must not run past the content");
    }

    #[test]
    fn g_jumps_to_top_and_capital_g_to_bottom() {
        let mut s = PostDetailScreen::new(entry("p1"));
        s.max_scroll.set(42);
        s.scroll = 20;
        s.handle_key(key(KeyCode::Char('g')));
        assert_eq!(s.scroll, 0);
        s.handle_key(key(KeyCode::Char('G')));
        assert_eq!(s.scroll, 42, "G jumps to the bottom of the content");
    }

    #[test]
    fn j_at_bottom_with_more_replies_loads_them() {
        let mut s = PostDetailScreen::new(entry("p1"));
        s.loading_replies = false;
        s.next_replies_cursor = Some("c".into());
        s.max_scroll.set(0); // content fits; already at the bottom
        let intent = s.handle_key(key(KeyCode::Char('j')));
        assert_eq!(intent, PostDetailIntent::LoadMoreReplies);
        assert!(s.loading_replies);
    }

    /// A screen with two replies and the post body filling rows 0..10, as a
    /// frame would have left it. The anchors are what gate the arrows, so a
    /// headless test has to plant what `render` normally records.
    fn screen_with_replies() -> PostDetailScreen {
        let mut s = PostDetailScreen::new(entry("p1"));
        s.apply_replies_initial(Ok((vec![reply("r1", "p1"), reply("r2", "p1")], None)));
        s.max_scroll.set(100);
        *s.reply_anchors.borrow_mut() = vec![10, 20];
        s
    }

    #[test]
    fn the_arrows_scroll_the_post_before_they_select_replies() {
        let mut s = screen_with_replies();

        // Down reads the post body instead of leaping past it to the thread.
        for _ in 0..10 {
            s.handle_key(key(KeyCode::Down));
        }
        assert_eq!(s.scroll, 10);
        assert_eq!(s.selected_reply, None, "still reading the post");

        // With the first reply at the top of the view the arrows take over.
        s.handle_key(key(KeyCode::Down));
        assert_eq!(s.selected_reply, Some(0));
        assert_eq!(s.scroll, 10, "selecting it does not move the view");
        s.handle_key(key(KeyCode::Down));
        assert_eq!(s.selected_reply, Some(1));
        assert_eq!(s.scroll, 20, "the next reply scrolls into view");
        s.handle_key(key(KeyCode::Down));
        assert_eq!(s.selected_reply, Some(1), "stays on the last reply");
        s.handle_key(key(KeyCode::Up));
        assert_eq!(s.selected_reply, Some(0));

        // Selecting with the arrows retargets the reply-level keys, exactly as
        // J/K do.
        assert_eq!(
            s.handle_key(key(KeyCode::Char('b'))),
            PostDetailIntent::BookmarkReply {
                reply_id: "r1".into()
            }
        );
    }

    #[test]
    fn capital_j_still_jumps_to_the_replies_from_anywhere() {
        // The gate is on the arrows only: J means "take me to the thread".
        let mut s = screen_with_replies();
        s.handle_key(key(KeyCode::Char('J')));
        assert_eq!(s.selected_reply, Some(0));
        assert_eq!(s.scroll, 10, "and scrolls it into view");
    }

    #[test]
    fn the_arrows_select_at_once_when_the_whole_thread_is_on_screen() {
        // Nothing to scroll through, so gating Down on the body would leave it
        // dead: the threshold is capped at max_scroll.
        let mut s = screen_with_replies();
        s.max_scroll.set(0);
        s.handle_key(key(KeyCode::Down));
        assert_eq!(s.selected_reply, Some(0));
    }

    #[test]
    fn entering_the_replies_never_scrolls_the_view_backwards() {
        // Already down at the second reply (G, PgDn, j…), Down enters the
        // thread where the reader is, not back at the top of it.
        let mut s = screen_with_replies();
        s.scroll = 20;
        s.handle_key(key(KeyCode::Down));
        assert_eq!(s.selected_reply, Some(1));
        assert_eq!(s.scroll, 20);
    }

    #[test]
    fn up_past_the_first_reply_drops_back_to_the_post() {
        let mut s = screen_with_replies();
        s.scroll = 10;
        s.handle_key(key(KeyCode::Down));
        assert_eq!(s.selected_reply, Some(0));

        s.handle_key(key(KeyCode::Up));
        assert_eq!(s.selected_reply, None, "focus returns to the post");
        assert_eq!(
            s.scroll, 10,
            "dropping the selection does not jump the view"
        );

        // With nothing selected the arrows are a plain line scroll again.
        s.handle_key(key(KeyCode::Up));
        assert_eq!(s.scroll, 9);
        assert_eq!(
            s.selected_reply, None,
            "and scrolling back up stays out of the replies"
        );
    }

    #[test]
    fn arrows_scroll_when_there_are_no_replies() {
        let mut s = PostDetailScreen::new(entry("p1"));
        s.max_scroll.set(100);
        s.handle_key(key(KeyCode::Down));
        s.handle_key(key(KeyCode::Down));
        assert_eq!(s.scroll, 2);
        assert_eq!(s.selected_reply, None);
        s.handle_key(key(KeyCode::Up));
        assert_eq!(s.scroll, 1);
    }

    #[test]
    fn down_on_the_last_reply_loads_the_next_page() {
        let mut s = PostDetailScreen::new(entry("p1"));
        s.apply_replies_initial(Ok((vec![reply("r1", "p1")], Some("c".into()))));
        *s.reply_anchors.borrow_mut() = vec![10];
        s.handle_key(key(KeyCode::Char('J')));
        assert_eq!(s.selected_reply, Some(0));

        let intent = s.handle_key(key(KeyCode::Down));
        assert_eq!(intent, PostDetailIntent::LoadMoreReplies);
        assert!(s.loading_replies);
        assert_eq!(
            s.selected_reply,
            Some(0),
            "the selection waits for the page"
        );

        // One request per press while it is in flight.
        assert_eq!(
            s.handle_key(key(KeyCode::Down)),
            PostDetailIntent::None,
            "no second request while loading"
        );
    }

    #[test]
    fn the_wheel_scrolls_without_moving_the_reply_selection() {
        // The wheel synthesises Up/Down in App, which now select replies, so
        // post detail scrolls the wheel itself.
        let mut s = screen_with_replies();
        s.scroll = 10;

        s.wheel_scroll(false);
        s.wheel_scroll(false);
        assert_eq!(s.scroll, 12);
        assert_eq!(s.selected_reply, None, "the wheel picks nothing");
        s.wheel_scroll(true);
        assert_eq!(s.scroll, 11);
    }

    #[test]
    fn n_requests_more_only_with_cursor() {
        let mut s = PostDetailScreen::new(entry("p1"));
        s.loading_replies = false;
        assert_eq!(
            s.handle_key(key(KeyCode::Char('n'))),
            PostDetailIntent::None
        );

        s.next_replies_cursor = Some("c".into());
        assert_eq!(
            s.handle_key(key(KeyCode::Char('n'))),
            PostDetailIntent::LoadMoreReplies
        );
        assert!(s.loading_replies);
    }

    #[test]
    fn r_resets_and_requests_refresh() {
        let mut s = PostDetailScreen::new(entry("p1"));
        s.replies = vec![reply("r1", "p1")];
        s.next_replies_cursor = Some("c".into());
        s.loading_replies = false;
        assert_eq!(
            s.handle_key(key(KeyCode::Char('r'))),
            PostDetailIntent::RefreshReplies
        );
        assert!(s.replies.is_empty());
        assert!(s.next_replies_cursor.is_none());
        assert!(s.loading_replies);
    }

    #[test]
    fn apply_replies_initial_populates() {
        let mut s = PostDetailScreen::new(entry("p1"));
        s.apply_replies_initial(Ok((vec![reply("r1", "p1")], Some("cur".into()))));
        assert!(!s.loading_replies);
        assert_eq!(s.replies.len(), 1);
        assert_eq!(s.next_replies_cursor.as_deref(), Some("cur"));
    }

    #[test]
    fn apply_replies_initial_error_sets_error() {
        let mut s = PostDetailScreen::new(entry("p1"));
        s.apply_replies_initial(Err("boom".into()));
        assert_eq!(s.error.as_deref(), Some("boom"));
        assert!(!s.loading_replies);
    }

    #[test]
    fn apply_replies_more_appends() {
        let mut s = PostDetailScreen::new(entry("p1"));
        s.apply_replies_initial(Ok((vec![reply("r1", "p1")], Some("c".into()))));
        s.apply_replies_more(Ok((vec![reply("r2", "p1")], None)));
        assert_eq!(s.replies.len(), 2);
        assert!(s.next_replies_cursor.is_none());
    }

    #[test]
    fn compose_body_includes_separator_when_replies_present() {
        let mut s = PostDetailScreen::new(entry("p1"));
        s.apply_replies_initial(Ok((vec![reply("r1", "p1")], None)));
        let lines = s.compose_body(&Theme::dark(), false, 0);
        // Look for the replies separator marker.
        let body_text: String = lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|sp| sp.content.as_ref()))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(body_text.contains("replies"));
        assert!(body_text.contains("@bob"));
    }

    /// A screen whose first reply fetch has settled, so the status line shows
    /// the browse hints instead of "loading replies…".
    fn settled(e: Entry) -> PostDetailScreen {
        let mut s = PostDetailScreen::new(e);
        s.apply_replies_initial(Ok((Vec::new(), None)));
        s
    }

    /// The screen as one string per terminal row, for asserting on the reason
    /// prompt and the status line, neither of which `compose_body` produces.
    fn rendered_rows(s: &PostDetailScreen, width: u16, height: u16) -> Vec<String> {
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
        terminal
            .draw(|f| s.render(f, f.area(), &Theme::cyber(), false, None))
            .expect("draw");
        let buf = terminal.backend().buffer();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn e_edits_the_post_when_nothing_is_selected_and_the_reply_when_one_is() {
        let mut e = entry("p1");
        e.title = Some("Headline".into());
        e.is_public = true;
        let mut s = PostDetailScreen::new(e);
        s.apply_replies_initial(Ok((vec![reply("r1", "p1")], None)));

        // No selection → the post, carrying every editable field.
        assert_eq!(
            s.handle_key(key(KeyCode::Char('e'))),
            PostDetailIntent::EditEntry {
                post_id: "p1".into(),
                content: "hello\nworld".into(),
                title: Some("Headline".into()),
                topics: vec!["music".into()],
                is_public: true,
                is_nsfw: false,
            }
        );

        // Selecting a reply retargets `e`, exactly as it retargets `b`.
        s.handle_key(key(KeyCode::Char('J')));
        assert_eq!(
            s.handle_key(key(KeyCode::Char('e'))),
            PostDetailIntent::EditReply {
                reply_id: "r1".into(),
                content: "reply r1".into(),
            }
        );
    }

    #[test]
    fn e_is_offered_on_a_post_far_past_the_edit_window() {
        // The 5-minute window is the server's to enforce; the client offers the
        // key regardless and lets the 403 speak, the way `d` already does.
        let mut e = entry("p1");
        e.created_at = Some(OffsetDateTime::now_utc() - time::Duration::hours(3));
        let mut s = PostDetailScreen::new(e);
        assert!(matches!(
            s.handle_key(key(KeyCode::Char('e'))),
            PostDetailIntent::EditEntry { .. }
        ));
    }

    #[test]
    fn f_prompts_for_a_reason_and_enter_files_the_report() {
        let mut s = PostDetailScreen::new(entry("p1"));
        // `F` files nothing on its own, it opens the prompt.
        assert_eq!(
            s.handle_key(key(KeyCode::Char('F'))),
            PostDetailIntent::None
        );
        assert!(s.is_text_input(), "the prompt owns the keyboard");
        for c in "spam".chars() {
            s.handle_key(key(KeyCode::Char(c)));
        }
        s.handle_key(key(KeyCode::Backspace));
        assert_eq!(
            s.handle_key(key(KeyCode::Enter)),
            PostDetailIntent::FlagEntry {
                post_id: "p1".into(),
                reason: Some("spa".into()),
            }
        );
        assert!(!s.is_text_input(), "submitting closes the prompt");
    }

    #[test]
    fn f_reports_the_selected_reply() {
        let mut s = PostDetailScreen::new(entry("p1"));
        s.apply_replies_initial(Ok((vec![reply("r1", "p1"), reply("r2", "p1")], None)));
        s.handle_key(key(KeyCode::Char('J')));
        s.handle_key(key(KeyCode::Char('J')));
        assert_eq!(s.selected_reply, Some(1));

        s.handle_key(key(KeyCode::Char('F')));
        assert_eq!(
            s.handle_key(key(KeyCode::Enter)),
            PostDetailIntent::FlagReply {
                reply_id: "r2".into(),
                reason: None,
            }
        );
    }

    #[test]
    fn a_blank_reason_files_the_report_without_one() {
        // The reason is optional, so an empty submit is valid and travels as
        // `None` rather than as an empty string.
        let mut s = PostDetailScreen::new(entry("p1"));
        s.handle_key(key(KeyCode::Char('F')));
        assert_eq!(
            s.handle_key(key(KeyCode::Enter)),
            PostDetailIntent::FlagEntry {
                post_id: "p1".into(),
                reason: None,
            }
        );

        // So does a reason that is nothing but spaces.
        s.handle_key(key(KeyCode::Char('F')));
        s.handle_key(key(KeyCode::Char(' ')));
        s.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(
            s.handle_key(key(KeyCode::Enter)),
            PostDetailIntent::FlagEntry {
                post_id: "p1".into(),
                reason: None,
            }
        );
    }

    #[test]
    fn the_reason_stops_at_the_servers_character_cap() {
        let mut s = PostDetailScreen::new(entry("p1"));
        s.handle_key(key(KeyCode::Char('F')));
        for _ in 0..(MAX_FLAG_REASON + 50) {
            s.handle_key(key(KeyCode::Char('x')));
        }
        match s.handle_key(key(KeyCode::Enter)) {
            PostDetailIntent::FlagEntry {
                reason: Some(reason),
                ..
            } => assert_eq!(
                reason.chars().count(),
                MAX_FLAG_REASON,
                "typing stops at the cap instead of building a body the API rejects"
            ),
            other => panic!("expected a reasoned FlagEntry, got {other:?}"),
        }
    }

    #[test]
    fn a_reason_can_be_pasted_and_edited_at_the_caret() {
        // The shared field gives this screen the same editing the feeds have:
        // bracketed paste (newlines collapsed so it cannot submit) and caret
        // keys, not just append-and-backspace.
        let mut s = PostDetailScreen::new(entry("p1"));
        s.paste_text("dropped"); // no prompt open yet
        assert!(!s.is_text_input());

        s.handle_key(key(KeyCode::Char('F')));
        s.paste_text("copy\npasted");
        s.handle_key(key(KeyCode::Home));
        for c in "why: ".chars() {
            s.handle_key(key(KeyCode::Char(c)));
        }
        assert_eq!(
            s.handle_key(key(KeyCode::Enter)),
            PostDetailIntent::FlagEntry {
                post_id: "p1".into(),
                reason: Some("why: copy pasted".into()),
            }
        );
    }

    #[test]
    fn esc_and_cancel_flag_prompt_both_abandon_the_report() {
        let mut s = PostDetailScreen::new(entry("p1"));

        // Esc reaching the screen closes the prompt and files nothing.
        s.handle_key(key(KeyCode::Char('F')));
        assert_eq!(s.handle_key(key(KeyCode::Esc)), PostDetailIntent::None);
        assert!(!s.is_text_input());

        // The app's Esc hook does the same, and says whether it acted so a
        // second Esc can keep its usual "go back" meaning.
        s.handle_key(key(KeyCode::Char('F')));
        assert!(s.cancel_flag_prompt(), "closed the open prompt");
        assert!(!s.cancel_flag_prompt(), "nothing left to close");
        assert!(!s.is_text_input());
    }

    #[test]
    fn keys_typed_into_a_reason_never_reach_the_screens_bindings() {
        // Every bare letter is text while the prompt is open, so selecting,
        // deleting and bookmarking all stay out of the way.
        let mut s = PostDetailScreen::new(entry("p1"));
        s.apply_replies_initial(Ok((vec![reply("r1", "p1")], None)));
        s.handle_key(key(KeyCode::Char('F')));
        for c in "Jdyb".chars() {
            assert_eq!(s.handle_key(key(KeyCode::Char(c))), PostDetailIntent::None);
        }
        assert_eq!(s.selected_reply, None, "J did not move the selection");
        assert!(!s.confirming_delete, "d did not arm a delete");
        assert_eq!(
            s.handle_key(key(KeyCode::Enter)),
            PostDetailIntent::FlagEntry {
                post_id: "p1".into(),
                reason: Some("Jdyb".into()),
            }
        );
    }

    #[test]
    fn is_text_input_is_false_until_the_prompt_opens() {
        let mut s = PostDetailScreen::new(entry("p1"));
        assert!(!s.is_text_input(), "browsing captures no text");
        s.handle_key(key(KeyCode::Char('F')));
        assert!(s.is_text_input());
    }

    #[test]
    fn the_edited_marker_shows_only_on_edited_items() {
        let mut e = entry("p1");
        let mut edited_reply = reply("r1", "p1");
        edited_reply.edited_at = Some(OffsetDateTime::now_utc());

        // Nothing edited: no marker anywhere.
        let mut s = PostDetailScreen::new(e.clone());
        s.apply_replies_initial(Ok((vec![reply("r0", "p1")], None)));
        assert!(
            !body_text(&s).iter().any(|l| l.contains("(edited)")),
            "an untouched post and reply say nothing"
        );

        // The entry's own `editedAt` marks its author line.
        e.edited_at = Some(OffsetDateTime::now_utc());
        let mut s = PostDetailScreen::new(e);
        s.apply_replies_initial(Ok((vec![reply("r0", "p1"), edited_reply], None)));
        let body = body_text(&s);
        assert!(
            body.iter()
                .any(|l| l.starts_with("@alice") && l.contains("(edited)")),
            "the entry header carries the marker: {body:?}"
        );
        // Exactly one of the two replies is marked.
        assert_eq!(
            body.iter()
                .filter(|l| l.starts_with("@bob") && l.contains("(edited)"))
                .count(),
            1,
            "only the edited reply is marked: {body:?}"
        );
    }

    #[test]
    fn apply_entry_edit_applies_only_the_fields_it_carries() {
        let mut e = entry("p1");
        e.title = Some("Keep Me".into());
        e.created_at = Some(OffsetDateTime::now_utc());
        let created = e.created_at;
        let mut s = PostDetailScreen::new(e);

        s.apply_entry_edit(&EntryEdit {
            content: Some("corrected".into()),
            topics: Some(vec!["rust".into()]),
            is_nsfw: Some(true),
            ..EntryEdit::default()
        });

        assert_eq!(s.entry.content, "corrected");
        assert_eq!(s.entry.topics, vec!["rust".to_string()]);
        assert!(s.entry.is_nsfw);
        assert_eq!(
            s.entry.title.as_deref(),
            Some("Keep Me"),
            "an omitted field is left alone"
        );
        assert_eq!(s.entry.created_at, created, "createdAt never changes");
        assert!(s.entry.edited_at.is_some(), "the marker appears at once");
        assert!(body_text(&s).iter().any(|l| l.contains("(edited)")));
    }

    #[test]
    fn apply_entry_edit_removes_a_title_and_sets_a_new_one() {
        let mut e = entry("p1");
        e.title = Some("Old".into());
        let mut s = PostDetailScreen::new(e);

        s.apply_entry_edit(&EntryEdit {
            title: Some(cs_api::TitleEdit::Set("New".into())),
            ..EntryEdit::default()
        });
        assert_eq!(s.entry.title.as_deref(), Some("New"));

        s.apply_entry_edit(&EntryEdit {
            title: Some(cs_api::TitleEdit::Remove),
            ..EntryEdit::default()
        });
        assert_eq!(s.entry.title, None, "an empty title is a removal");
    }

    #[test]
    fn apply_reply_edit_touches_only_the_matching_reply() {
        let mut s = PostDetailScreen::new(entry("p1"));
        s.apply_replies_initial(Ok((vec![reply("r1", "p1"), reply("r2", "p1")], None)));

        assert!(s.apply_reply_edit("r2", "corrected".into()));
        assert_eq!(s.replies[1].content, "corrected");
        assert!(s.replies[1].edited_at.is_some());
        assert_eq!(
            s.replies[0].content, "reply r1",
            "the neighbour is untouched"
        );
        assert!(s.replies[0].edited_at.is_none());

        assert!(
            !s.apply_reply_edit("nope", "x".into()),
            "a reply that isn't on this page reports back as a miss"
        );
    }

    #[test]
    fn the_reason_prompt_renders_its_label_the_typed_text_and_its_keys() {
        let mut s = PostDetailScreen::new(entry("p1"));
        s.handle_key(key(KeyCode::Char('F')));
        for c in "bot".chars() {
            s.handle_key(key(KeyCode::Char(c)));
        }
        let rows = rendered_rows(&s, 80, 12);
        assert!(
            rows.iter().any(|r| r.contains("reason (optional): bot")),
            "the field shows the label and what was typed: {rows:?}"
        );
        assert!(
            rows.iter()
                .any(|r| r.contains("report this post") && r.contains("enter send")),
            "the status line names the target and the keys: {rows:?}"
        );
        assert!(
            rows.iter().any(|r| r.contains("3/500")),
            "and how much of the reason budget is spent: {rows:?}"
        );
    }

    #[test]
    fn the_status_line_notes_a_closed_edit_window_but_still_offers_the_key() {
        // Fresh post: the plain hint.
        let mut e = entry("p1");
        e.created_at = Some(OffsetDateTime::now_utc());
        let rows = rendered_rows(&settled(e), 200, 10);
        let status = rows.join("\n");
        assert!(status.contains("e edit"), "the key is offered: {status:?}");
        assert!(!status.contains("5m passed"), "no note yet: {status:?}");
        assert!(status.contains("F flag"), "so is flagging: {status:?}");

        // Old post: the hint says the window has passed, and still offers `e`.
        let mut e = entry("p1");
        e.created_at = Some(OffsetDateTime::now_utc() - time::Duration::hours(1));
        let rows = rendered_rows(&settled(e), 200, 10);
        let status = rows.join("\n");
        assert!(
            status.contains("e edit (5m passed)"),
            "a soft hint, not a removal: {status:?}"
        );

        // Unknown publish time: fail open, no discouraging note.
        let rows = rendered_rows(&settled(entry("p1")), 200, 10);
        let status = rows.join("\n");
        assert!(status.contains("e edit"));
        assert!(
            !status.contains("5m passed"),
            "a timestamp we never received can't close the window: {status:?}"
        );
    }

    #[test]
    fn within_edit_window_fails_open_and_expires_on_a_known_timestamp() {
        assert!(
            within_edit_window(None),
            "no timestamp means the server decides"
        );
        assert!(within_edit_window(Some(OffsetDateTime::now_utc())));
        assert!(within_edit_window(Some(
            OffsetDateTime::now_utc() - time::Duration::seconds(299)
        )));
        assert!(!within_edit_window(Some(
            OffsetDateTime::now_utc() - time::Duration::seconds(301)
        )));
    }
}
