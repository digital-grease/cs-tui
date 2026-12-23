//! Compose screen — entry or reply, with $EDITOR for body content and an
//! inline confirmation step.
//!
//! An entry or guild thread may carry one event (v0.9.8 § Events), typed as a
//! title plus start, end, where and link fields that appear once the title is
//! filled in. Times are `YYYY-MM-DD HH:MM` with an optional UTC offset; see
//! [`super::event::parse_event_time`]. A new entry can also turn replies off,
//! which is fixed once published.
//!
//! Entries and replies may carry one jukebox track (v0.8.10 § Create Entry,
//! § Create Reply). It is typed as one `url | artist | title | genre` line
//! rather than four fields, which is the shape the `/song` command already uses
//! in chat, so there is one syntax to learn instead of two. Images are not
//! offered at all: v0.8.10 makes them website-uploaded and inline in the body,
//! so there is nothing for this screen to attach.
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use cs_api::{
    without_events_topic, Attachment, Entry, EntryEdit, Event, NewEntry, Patch, Reply, TitleEdit,
    MAX_AUDIO_ARTIST_LEN, MAX_AUDIO_GENRE_LEN, MAX_AUDIO_TITLE_LEN, MAX_CONTENT_WARNING_LEN,
    MAX_EVENT_LOCATION_LEN, MAX_EVENT_TITLE_LEN,
};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;
use time::{OffsetDateTime, UtcOffset};

use super::theme::Theme;

/// What an entry looked like when an edit began (v0.8.4 § Edit Entry).
///
/// The patch is a diff against this snapshot, because "every field is optional;
/// only what you send changes": a field the user never touched is left out of
/// the request entirely and the server keeps it. Without the snapshot there is
/// no way to tell "the title was already blank" from "the user cleared a title
/// that was set", and those are different operations on the wire.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EntrySnapshot {
    /// Body as published, so a body the user did not re-edit is not re-sent.
    pub content: String,
    /// Title as published. `None` means the entry has no title.
    pub title: Option<String>,
    /// Topic list as published, minus the server-managed `events` topic
    /// (v0.9.8), which is not the author's to edit. An edit replaces this list
    /// wholesale.
    pub topics: Vec<String>,
    /// Whether the entry is readable without logging in.
    pub is_public: bool,
    /// NSFW flag.
    pub is_nsfw: bool,
    /// Content warning as published, trimmed (v0.9.0). `None` means none.
    pub content_warning: Option<String>,
    /// The entry's URL slug. Frozen once published so share links keep working,
    /// so this is shown read-only and never sent.
    pub slug: Option<String>,
    /// Attachments as published. An edit replaces the list wholesale
    /// (§ Edit Entry), so the patch needs to know what was there to tell
    /// "unchanged" from "cleared".
    pub attachments: Vec<Attachment>,
    /// The entry's event as published (v0.9.8). The edit sends `event` only
    /// when what the fields describe differs from this.
    pub event: Option<Event>,
    /// Replies are off. Fixed once published, so shown and never sent.
    pub replies_disabled: bool,
}

impl EntrySnapshot {
    /// Take the snapshot from the entry about to be edited.
    pub fn from_entry(entry: &Entry) -> Self {
        Self {
            content: entry.content.clone(),
            title: entry.title.clone(),
            topics: without_events_topic(&entry.topics),
            is_public: entry.is_public,
            is_nsfw: entry.is_nsfw,
            content_warning: entry.cw().map(str::to_string),
            slug: entry.slug.clone(),
            attachments: entry.attachments.clone(),
            event: entry.event.clone(),
            replies_disabled: entry.replies_disabled,
        }
    }

    /// The published track as a `url | artist | title | genre` line, for
    /// prefilling the field.
    fn track_line(&self) -> String {
        match self.attachments.first() {
            Some(Attachment::Audio {
                src,
                artist,
                title,
                genre,
                ..
            }) => format!("{src} | {artist} | {title} | {genre}"),
            _ => String::new(),
        }
    }

    /// Whether this screen may rewrite the entry's attachments.
    ///
    /// No, once the entry carries something this screen cannot express. Two
    /// cases, and the second is the one that is easy to miss:
    ///
    /// - A shape with no field at all: a legacy image, or something added to
    ///   the API after this build.
    /// - An audio attachment whose metadata does not survive the one-line
    ///   `url | artist | title | genre` form. A stored `artist` of `"AC|DC"`
    ///   re-splits into five parts; an uppercase `genre` fails the lowercase
    ///   rule; a `src` the host check does not know fails that. Testing the
    ///   *variant* alone let those through, and the unparseable line then
    ///   refused every submit — § Edit Entry sends one patch for the whole
    ///   entry, so a track it could not read locked out the title, the body and
    ///   the flags too, on an entry the user had five minutes to fix.
    ///
    /// § Edit Entry replaces the whole attachment list, so offering the field
    /// in either case would mean sending a list that silently dropped what is
    /// there — and sending an image back is a `400` anyway. Leaving
    /// `attachments` out of the patch is what keeps it.
    fn track_is_editable(&self) -> bool {
        match self.attachments.as_slice() {
            [] => true,
            [Attachment::Audio { .. }] => {
                matches!(parse_track_line(&self.track_line()), Ok(Some(_)))
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposeKind {
    NewEntry,
    Reply {
        post_id: String,
        parent_reply_id: Option<String>,
    },
    NewNote,
    UpdateNote {
        note_id: String,
        /// The note's topics when the edit began.
        topics: Vec<String>,
    },
    /// A new thread in a guild's forum.
    GuildThread {
        guild_slug: String,
    },
    /// Editing an entry that is already published (v0.8.4 § Edit Entry).
    ///
    /// `original` is what the entry looked like when the edit began; it rides
    /// along in the kind so that any construction path, including a plain
    /// [`ComposeScreen::new`], prefills the fields and diffs against them.
    EditEntry {
        post_id: String,
        /// Boxed: with its event (v0.9.8) the snapshot dwarfs every other kind.
        original: Box<EntrySnapshot>,
    },
    /// Editing a reply that is already posted (v0.8.4 § Edit Reply). Content is
    /// the only editable field there, and it is required.
    EditReply {
        reply_id: String,
        original_content: String,
    },
}

impl ComposeKind {
    /// The kind for editing `entry` (v0.8.4 § Edit Entry), snapshot included.
    /// Build it this way rather than by hand: the snapshot is what every field
    /// prefills from and what the patch is diffed against.
    pub fn edit_entry(entry: &Entry) -> Self {
        Self::EditEntry {
            post_id: entry.post_id.clone(),
            original: Box::new(EntrySnapshot::from_entry(entry)),
        }
    }

    /// The kind for editing `reply` (v0.8.4 § Edit Reply), carrying the posted
    /// content so an edit that changes nothing can be refused.
    pub fn edit_reply(reply: &Reply) -> Self {
        Self::EditReply {
            reply_id: reply.reply_id.clone(),
            original_content: reply.content.clone(),
        }
    }

    /// Whether `other` is about the same thing: the same post, note or thread,
    /// whatever snapshot of it the two were opened on.
    pub fn same_target(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::EditEntry { post_id: a, .. }, Self::EditEntry { post_id: b, .. })
            | (Self::EditReply { reply_id: a, .. }, Self::EditReply { reply_id: b, .. })
            | (Self::UpdateNote { note_id: a, .. }, Self::UpdateNote { note_id: b, .. }) => a == b,
            _ => self == other,
        }
    }

    fn has_topics(&self) -> bool {
        matches!(
            self,
            Self::NewEntry
                | Self::NewNote
                | Self::UpdateNote { .. }
                | Self::GuildThread { .. }
                | Self::EditEntry { .. }
        )
    }

    /// Public/NSFW flags apply to top-level entries only — not guild threads,
    /// replies, or notes.
    fn has_visibility_toggles(&self) -> bool {
        matches!(self, Self::NewEntry | Self::EditEntry { .. })
    }

    /// A content warning (v0.9.0 § Create Entry, § Edit Entry) goes on
    /// top-level entries only, the same set that carries the NSFW flag.
    fn has_content_warning(&self) -> bool {
        self.has_visibility_toggles()
    }

    /// An event (v0.9.8 § Events) goes on entries, entry edits and guild
    /// threads: § Create Entry, § Edit Entry and § Create Guild Thread all
    /// take `event`. Not replies, and not notes, which are not posts.
    fn has_event(&self) -> bool {
        matches!(
            self,
            Self::NewEntry | Self::EditEntry { .. } | Self::GuildThread { .. }
        )
    }

    /// Turning replies off (v0.9.8 `repliesDisabled`) is a create-time choice
    /// on an entry: it is fixed once published, and § Create Guild Thread does
    /// not take it.
    fn has_replies_toggle(&self) -> bool {
        matches!(self, Self::NewEntry)
    }

    /// Titles are valid on top-level entries, guild threads, and entry edits.
    fn has_title(&self) -> bool {
        matches!(
            self,
            Self::NewEntry | Self::GuildThread { .. } | Self::EditEntry { .. }
        )
    }

    /// Whether this kind may carry a jukebox track.
    ///
    /// Entries, replies and entry edits (§ Create Entry, § Create Reply, § Edit
    /// Entry). Not notes, which are not posts; not guild threads, whose
    /// documented body has no `attachments` field; and not a reply edit, where
    /// content is the only thing § Edit Reply accepts.
    fn has_attachment(&self) -> bool {
        match self {
            Self::NewEntry | Self::Reply { .. } => true,
            Self::EditEntry { original, .. } => original.track_is_editable(),
            Self::NewNote
            | Self::UpdateNote { .. }
            | Self::GuildThread { .. }
            | Self::EditReply { .. } => false,
        }
    }

    /// The fields Tab cycles through, in order. Empty for a kind with nothing
    /// to focus.
    ///
    /// One list, read by both [`ComposeScreen::new`] (which starts on its first
    /// entry) and `cycle_focus`. Keeping them apart is how a screen ends up
    /// opening focused on a field its own Tab order does not contain, which is
    /// exactly what a reply became the moment it gained a track field.
    fn focus_order(&self) -> &'static [ConfirmField] {
        match self {
            Self::NewEntry => &[
                ConfirmField::Title,
                ConfirmField::Slug,
                ConfirmField::Topics,
                ConfirmField::Track,
                ConfirmField::Warning,
                ConfirmField::EventTitle,
                ConfirmField::EventStart,
                ConfirmField::EventEnd,
                ConfirmField::EventWhere,
                ConfirmField::EventLink,
                ConfirmField::Public,
                ConfirmField::Nsfw,
                ConfirmField::NoReplies,
            ],
            Self::NewNote | Self::UpdateNote { .. } => &[ConfirmField::Topics],
            Self::GuildThread { .. } => &[
                ConfirmField::Title,
                ConfirmField::Slug,
                ConfirmField::Topics,
                ConfirmField::EventTitle,
                ConfirmField::EventStart,
                ConfirmField::EventEnd,
                ConfirmField::EventWhere,
                ConfirmField::EventLink,
            ],
            // No Slug: an edit cannot change it (§ Edit Entry). The track is
            // offered only while the entry carries nothing this screen cannot
            // express; `has_attachment` is what decides.
            Self::EditEntry { .. } if self.has_attachment() => &[
                ConfirmField::Title,
                ConfirmField::Topics,
                ConfirmField::Track,
                ConfirmField::Warning,
                ConfirmField::EventTitle,
                ConfirmField::EventStart,
                ConfirmField::EventEnd,
                ConfirmField::EventWhere,
                ConfirmField::EventLink,
                ConfirmField::Public,
                ConfirmField::Nsfw,
            ],
            Self::EditEntry { .. } => &[
                ConfirmField::Title,
                ConfirmField::Topics,
                ConfirmField::Warning,
                ConfirmField::EventTitle,
                ConfirmField::EventStart,
                ConfirmField::EventEnd,
                ConfirmField::EventWhere,
                ConfirmField::EventLink,
                ConfirmField::Public,
                ConfirmField::Nsfw,
            ],
            // A reply has no topics or flags, but since v0.8.10 it may carry a
            // track, so it is no longer a screen with nothing to focus.
            Self::Reply { .. } => &[ConfirmField::Track],
            Self::EditReply { .. } => &[],
        }
    }

    /// Why the track field is missing on an entry edit that has an attachment
    /// this screen cannot express, so the absence reads as deliberate.
    fn locked_attachment_note(&self) -> Option<&'static str> {
        match self {
            Self::EditEntry { original, .. } if !original.track_is_editable() => {
                Some("this post's attachment can't be edited here, and is kept as it is")
            }
            _ => None,
        }
    }

    /// A custom per-author URL slug is accepted on entries and guild threads.
    /// Never on an edit: § Edit Entry freezes the slug at publish time and
    /// answers `400` to one that is sent anyway.
    fn has_slug(&self) -> bool {
        matches!(self, Self::NewEntry | Self::GuildThread { .. })
    }

    /// The published slug to show read-only, so the user can see why it is not
    /// editable. `None` for every kind that can still choose one.
    fn frozen_slug(&self) -> Option<&str> {
        match self {
            Self::EditEntry { original, .. } => original.slug.as_deref(),
            _ => None,
        }
    }

    /// The pre-edit entry values, for the one kind that carries them.
    fn entry_original(&self) -> Option<&EntrySnapshot> {
        match self {
            Self::EditEntry { original, .. } => Some(original),
            _ => None,
        }
    }

    /// Whether this kind changes something that already exists on the server,
    /// so the screen can say "delete it" instead of "post it" when the body is
    /// blank, and refuse a submit that would change nothing.
    pub fn is_edit(&self) -> bool {
        matches!(self, Self::EditEntry { .. } | Self::EditReply { .. })
    }

    /// The bordered-box title for this compose kind, shared by the confirm
    /// screen and the built-in editor.
    pub fn title(&self) -> String {
        match self {
            Self::NewEntry => " cs-tui • new post ".to_string(),
            Self::Reply { post_id, .. } => format!(" cs-tui • reply to {post_id} "),
            Self::NewNote => " cs-tui • new note ".to_string(),
            Self::UpdateNote { note_id, .. } => format!(" cs-tui • edit note {note_id} "),
            Self::GuildThread { guild_slug } => {
                format!(" cs-tui • new thread in {guild_slug} ")
            }
            Self::EditEntry { post_id, .. } => format!(" cs-tui • edit post {post_id} "),
            Self::EditReply { reply_id, .. } => format!(" cs-tui • edit reply {reply_id} "),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmField {
    Title,
    Slug,
    Topics,
    /// The one jukebox track an entry or reply may carry (§ Create Entry).
    Track,
    /// The entry's content warning (v0.9.0 § Create Entry).
    Warning,
    /// The event's title (v0.9.8 § Events). Blank means no event, and the
    /// four fields below are only offered once it is filled in.
    EventTitle,
    /// When the event starts, `YYYY-MM-DD HH:MM [offset]`.
    EventStart,
    /// When it ends: the same form, or a bare `HH:MM`. Optional.
    EventEnd,
    /// Where it happens, free text. Optional.
    EventWhere,
    /// An `https://` link for it. Optional.
    EventLink,
    Public,
    Nsfw,
    /// Turn replies off (v0.9.8 `repliesDisabled`). New entries only.
    NoReplies,
}

impl ConfirmField {
    /// The event fields that only exist once the event has a title.
    fn is_event_detail(self) -> bool {
        matches!(
            self,
            Self::EventStart | Self::EventEnd | Self::EventWhere | Self::EventLink
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposeIntent {
    Quit,
    /// User confirmed: send to the API.
    Submit,
    /// Re-open `$EDITOR` on the current body (Ctrl+E).
    Edit,
    None,
}

/// An id no other form of this run has, so the answer to a submit can find the
/// form it came from.
pub fn next_form_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[derive(Debug)]
pub struct ComposeScreen {
    /// See [`next_form_id`].
    pub id: u64,
    pub kind: ComposeKind,
    pub content: String,
    pub title_input: String,
    pub slug_input: String,
    pub topics_input: String,
    /// The jukebox track as one `url | artist | title | genre` line. Blank means
    /// no track; on an edit, blank where there was one removes it.
    pub track_input: String,
    /// The content warning readers see before the entry. Blank means none; on
    /// an edit, blank where there was one removes it.
    pub warning_input: String,
    /// The event's title. Blank means no event; on an edit, blank where there
    /// was one removes it.
    pub event_title_input: String,
    /// The event's start, as typed.
    pub event_start_input: String,
    /// The event's end, as typed. Blank means none.
    pub event_end_input: String,
    /// The event's location. Blank means none.
    pub event_where_input: String,
    /// The event's link. Blank means none.
    pub event_link_input: String,
    pub is_public: bool,
    pub is_nsfw: bool,
    /// Nobody may reply (v0.9.8). New entries only; fixed once published.
    pub replies_disabled: bool,
    /// The event fields as an edit prefilled them, so an event the user did
    /// not touch is neither re-checked nor re-sent. What the server stored may
    /// not pass this client's checks (an underway start, a link it would not
    /// accept) and must not lock every other field of the edit out.
    event_prefill: Option<EventInputs>,
    pub focused: ConfirmField,
    pub submitting: bool,
    pub error: Option<String>,
}

impl ComposeScreen {
    /// Build the confirm screen for `kind` over an already-composed body.
    ///
    /// A create kind starts blank. An edit kind prefills every editable field
    /// from the snapshot its kind carries, and it does so here rather than in a
    /// separate constructor so no caller can produce a half-filled edit screen:
    /// the patch is a diff against those values, so a blank title field on a
    /// titled entry would read as "remove the title" and a false `is_public` on
    /// a public entry would read as "make it private".
    pub fn new(kind: ComposeKind, content: String) -> Self {
        let focused = kind
            .focus_order()
            .first()
            .copied()
            .unwrap_or(ConfirmField::Topics);
        let (title_input, slug_input, topics_input, track_input, warning_input, is_public, is_nsfw) =
            match kind.entry_original() {
                Some(original) => (
                    original.title.clone().unwrap_or_default(),
                    original.slug.clone().unwrap_or_default(),
                    original.topics.join(", "),
                    original.track_line(),
                    original.content_warning.clone().unwrap_or_default(),
                    original.is_public,
                    original.is_nsfw,
                ),
                None => (
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                    false,
                    false,
                ),
            };
        let event_prefill = kind
            .entry_original()
            .and_then(|original| original.event.as_ref())
            .map(EventInputs::from_event);
        let event = event_prefill.clone().unwrap_or_default();
        Self {
            id: next_form_id(),
            kind,
            content,
            title_input,
            slug_input,
            topics_input,
            track_input,
            warning_input,
            event_title_input: event.title,
            event_start_input: event.start,
            event_end_input: event.end,
            event_where_input: event.location,
            event_link_input: event.link,
            is_public,
            is_nsfw,
            replies_disabled: false,
            event_prefill,
            focused,
            submitting: false,
            error: None,
        }
    }

    /// Build the confirm screen for editing a published entry (v0.8.4 § Edit
    /// Entry), with `content` as the body the editor produced.
    ///
    /// Every editable field round-trips from `entry`, and the snapshot the
    /// screen keeps is the entry as published, not `content`, so a body the
    /// user left alone is not re-sent.
    pub fn from_entry(entry: &Entry, content: String) -> Self {
        Self::new(ComposeKind::edit_entry(entry), content)
    }

    /// Build the confirm screen for editing a posted reply (v0.8.4 § Edit
    /// Reply), with `content` as the body the editor produced. Content is the
    /// only field a reply edit can change, so there is nothing else to carry.
    pub fn from_reply(reply: &Reply, content: String) -> Self {
        Self::new(ComposeKind::edit_reply(reply), content)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> ComposeIntent {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return ComposeIntent::Quit;
        }
        if self.submitting {
            return ComposeIntent::None;
        }
        if key.code == KeyCode::Char('d') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return self.try_submit();
        }
        // Ctrl+E re-opens the editor on the body (plain `e` is a typed char in
        // the title/slug/topics fields, so it must be modified).
        if key.code == KeyCode::Char('e') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return ComposeIntent::Edit;
        }
        match key.code {
            KeyCode::Tab => {
                self.cycle_focus(false);
            }
            KeyCode::BackTab => {
                self.cycle_focus(true);
            }
            KeyCode::Enter => {
                return self.try_submit();
            }
            KeyCode::Char(' ') if !self.focused_is_text() => {
                self.toggle_current();
            }
            KeyCode::Backspace => {
                if let Some(field) = self.focused_text_mut() {
                    field.pop();
                }
            }
            KeyCode::Char(c) if !super::input::is_chord(&key) => {
                if let Some(field) = self.focused_text_mut() {
                    field.push(c);
                }
            }
            _ => {}
        }
        ComposeIntent::None
    }

    /// Insert bracketed-paste text into the focused single-line field, with
    /// newlines collapsed to spaces (these fields stay single-line, and a stray
    /// pasted newline must not trigger the Enter-to-submit path).
    pub fn paste_into_focused(&mut self, text: &str) {
        if self.submitting {
            return;
        }
        let cleaned = super::input::collapse_newlines(text);
        if let Some(field) = self.focused_text_mut() {
            field.push_str(&cleaned);
        }
    }

    /// Whether the focused field accepts typed characters.
    fn focused_is_text(&self) -> bool {
        matches!(
            self.focused,
            ConfirmField::Title
                | ConfirmField::Slug
                | ConfirmField::Topics
                | ConfirmField::Track
                | ConfirmField::Warning
                | ConfirmField::EventTitle
                | ConfirmField::EventStart
                | ConfirmField::EventEnd
                | ConfirmField::EventWhere
                | ConfirmField::EventLink
        )
    }

    /// The text buffer for the focused field, if it's a text field.
    fn focused_text_mut(&mut self) -> Option<&mut String> {
        match self.focused {
            ConfirmField::Title => Some(&mut self.title_input),
            ConfirmField::Slug => Some(&mut self.slug_input),
            ConfirmField::Topics => Some(&mut self.topics_input),
            ConfirmField::Track => Some(&mut self.track_input),
            ConfirmField::Warning => Some(&mut self.warning_input),
            ConfirmField::EventTitle => Some(&mut self.event_title_input),
            ConfirmField::EventStart => Some(&mut self.event_start_input),
            ConfirmField::EventEnd => Some(&mut self.event_end_input),
            ConfirmField::EventWhere => Some(&mut self.event_where_input),
            ConfirmField::EventLink => Some(&mut self.event_link_input),
            ConfirmField::Public | ConfirmField::Nsfw | ConfirmField::NoReplies => None,
        }
    }

    /// The fields Tab visits right now: the kind's order, less the event
    /// details while the event has no title. Hiding them until then keeps a
    /// post without an event from walking through four fields it does not use.
    fn focus_order(&self) -> Vec<ConfirmField> {
        let has_event = !self.event_title_input.trim().is_empty();
        self.kind
            .focus_order()
            .iter()
            .copied()
            .filter(|f| has_event || !f.is_event_detail())
            .collect()
    }

    /// Whether the event detail fields are on screen.
    fn shows_event_details(&self) -> bool {
        self.kind.has_event() && !self.event_title_input.trim().is_empty()
    }

    fn cycle_focus(&mut self, backward: bool) {
        let order = self.focus_order();
        if order.is_empty() {
            return;
        }
        let i = order.iter().position(|f| *f == self.focused).unwrap_or(0);
        let len = order.len();
        let new_i = if backward {
            (i + len - 1) % len
        } else {
            (i + 1) % len
        };
        self.focused = order[new_i];
    }

    fn toggle_current(&mut self) {
        match self.focused {
            ConfirmField::Public => self.is_public = !self.is_public,
            ConfirmField::Nsfw => self.is_nsfw = !self.is_nsfw,
            ConfirmField::NoReplies => {
                if self.kind.has_replies_toggle() {
                    self.replies_disabled = !self.replies_disabled;
                }
            }
            ConfirmField::Title
            | ConfirmField::Slug
            | ConfirmField::Topics
            | ConfirmField::Track
            | ConfirmField::Warning
            | ConfirmField::EventTitle
            | ConfirmField::EventStart
            | ConfirmField::EventEnd
            | ConfirmField::EventWhere
            | ConfirmField::EventLink => {}
        }
    }

    /// The slug to send (trimmed; `None` when blank — server auto-generates).
    ///
    /// Always `None` for a kind that cannot choose one, which is what keeps an
    /// entry edit from sending the frozen slug it displays: § Edit Entry answers
    /// `400` to a slug.
    pub fn slug_to_send(&self) -> Option<String> {
        if !self.kind.has_slug() {
            return None;
        }
        let s = self.slug_input.trim();
        if s.is_empty() {
            None
        } else {
            Some(s.to_string())
        }
    }

    /// The `PATCH /v1/posts/:id` body this screen would send (v0.8.4 § Edit
    /// Entry), or `None` when the kind is not an entry edit.
    ///
    /// Only fields the user actually changed are set, since "every field is
    /// optional; only what you send changes". Clearing a title that was set is
    /// the one case where an empty field still sends something: it becomes
    /// [`TitleEdit::Remove`], which puts `""` on the wire and removes the title,
    /// where omitting the field would have kept it.
    ///
    /// `slug` is never sent: it is frozen at publish time. `attachments` is sent
    /// only when the user changed the track, and never at all once the entry
    /// carries an attachment this screen cannot express, so leaving the field
    /// out keeps what is there.
    pub fn entry_edit(&self) -> Option<EntryEdit> {
        let original = self.kind.entry_original()?;
        let mut edit = EntryEdit::default();
        if !same_text(&self.content, &original.content) {
            edit.content = Some(self.content.clone());
        }
        let title = self.title_input.trim();
        match (title.is_empty(), original.title.as_deref().map(str::trim)) {
            // Cleared a title that was set: a removal, not an omission.
            (true, Some(previous)) if !previous.is_empty() => {
                edit.title = Some(TitleEdit::Remove);
            }
            (true, _) => {}
            (false, previous) => {
                if previous != Some(title) {
                    edit.title = Some(TitleEdit::Set(title.to_string()));
                }
            }
        }
        let topics = without_events_topic(&self.parse_topics());
        if topics != original.topics {
            edit.topics = Some(topics);
        }
        if self.is_public != original.is_public {
            edit.is_public = Some(self.is_public);
        }
        if self.is_nsfw != original.is_nsfw {
            edit.is_nsfw = Some(self.is_nsfw);
        }
        // Same shape as the title: clearing a warning that was set sends `""`,
        // which § Edit Entry reads as a removal.
        let warning = self.warning_input.trim();
        if original.content_warning.as_deref().unwrap_or_default() != warning {
            edit.content_warning = Some(warning.to_string());
        }
        // Attachments are sent only when this screen can express what the entry
        // carries *and* the user changed it. Leaving the field out is what keeps
        // the current list (§ Edit Entry), which is the right answer both for an
        // untouched track and for the image an older entry may still hold.
        // An untouched field is not a change, whatever it happens to parse to.
        // Comparing the parsed attachment against the stored one instead was
        // wrong in both directions the round-trip is lossy: the parser trims
        // each part, and it fills in the `origin` the server may have omitted,
        // so an edit that changed only the title would re-send `attachments`,
        // rewrite the stored values and stamp `editedAt` for everyone.
        if self.kind.has_attachment() && self.track_input.trim() != original.track_line().trim() {
            let desired: Vec<Attachment> = match self.parse_track() {
                Ok(Some(track)) => vec![track],
                Ok(None) => Vec::new(),
                // Unparseable input is not a removal. `try_submit` refuses the
                // submit outright, and until then the patch must not claim the
                // user asked for the track to go.
                Err(_) => original.attachments.clone(),
            };
            if desired != original.attachments {
                edit.attachments = Some(desired);
            }
        }
        // The event, compared as what it describes rather than as typed text:
        // a prefilled start in another offset is the same instant. An
        // unreadable event is not a removal; `try_submit` refuses it first.
        edit.event = match (self.event_at(OffsetDateTime::now_utc()), &original.event) {
            (Ok(None), Some(_)) => Patch::Clear,
            (Ok(Some(event)), Some(previous)) if event == *previous => Patch::Skip,
            (Ok(Some(event)), _) => Patch::Set(event),
            (Ok(None), None) | (Err(_), _) => Patch::Skip,
        };
        Some(edit)
    }

    /// Whether an edit would actually change anything. A patch with no fields is
    /// a `400` (§ Edit Entry: "Send at least one, or you get a 400") and a reply
    /// edit that re-sends identical content only spends a rate-limit token and
    /// stamps `editedAt`, so both are refused before they leave the client.
    /// Always true for a create kind, which has nothing to compare against.
    fn edit_changes_something(&self) -> bool {
        match &self.kind {
            ComposeKind::EditEntry { .. } => self.entry_edit().is_some_and(|edit| !edit.is_empty()),
            ComposeKind::EditReply {
                original_content, ..
            } => !same_text(&self.content, original_content),
            _ => true,
        }
    }

    fn try_submit(&mut self) -> ComposeIntent {
        // Blanking the body is not an edit: content is required on a reply edit,
        // and an entry edit that clears it is rejected client-side rather than
        // turning a post into an empty one. Removing what you published is what
        // delete is for, so say so instead of offering to re-edit forever.
        if self.kind.is_edit() && self.content.trim().is_empty() {
            self.error = Some("content cannot be empty · delete it instead".into());
            return ComposeIntent::None;
        }
        if self.content.trim().is_empty() {
            self.error = Some("content is empty — ctrl+e to re-edit · esc to cancel".into());
            return ComposeIntent::None;
        }
        if self.kind.has_title() {
            let t = self.title_input.trim();
            // Like the topics below: a title left as published is not sent, so
            // whatever its length it must not lock the rest of the edit out.
            let untouched = self
                .kind
                .entry_original()
                .is_some_and(|o| o.title.as_deref().unwrap_or_default().trim() == t);
            if !untouched && cs_api::text_len(t) > 100 {
                self.error = Some("title must be ≤100 characters".into());
                return ComposeIntent::None;
            }
        }
        if self.kind.has_slug() {
            let s = self.slug_input.trim();
            if !s.is_empty() {
                // § Content Limits: "Entry slug | 60 chars". The form used to
                // pre-check 100 and say so, so a 75-character slug passed the
                // confirm screen and was then refused a step later by cs-api,
                // which has always had it right.
                if cs_api::text_len(s) > 60 {
                    self.error = Some("slug must be ≤60 characters".into());
                    return ComposeIntent::None;
                }
                if s.chars()
                    .any(|c| !c.is_ascii_lowercase() && !c.is_ascii_digit() && c != '-')
                {
                    self.error = Some("slug must be lowercase a-z, 0-9, or -".into());
                    return ComposeIntent::None;
                }
            }
        }
        if self.kind.has_topics() {
            // `events` is the server's (v0.9.8) and never sent, so it does not
            // count against the three.
            let parsed = without_events_topic(&self.parse_topics());
            // An edit that leaves the published topics alone does not send
            // them (`entry_edit`), so they are not this client's to judge:
            // whatever the server once accepted must not lock the edit out. A
            // note's go back as they came, which is the server's own list.
            let untouched = match &self.kind {
                ComposeKind::UpdateNote { topics, .. } => *topics == parsed,
                kind => kind
                    .entry_original()
                    .is_some_and(|original| original.topics == parsed),
            };
            if !untouched {
                if let Err(e) = cs_api::validate_topics(&parsed) {
                    self.error = Some(validation_text(&e));
                    return ComposeIntent::None;
                }
            }
        }
        // The crate owns the counting rule (UTF-16 units), so the form and the
        // request cannot disagree about what fits.
        if self.kind.has_content_warning()
            && cs_api::validate_content_warning(self.warning_input.trim()).is_err()
        {
            self.error = Some(format!(
                "content warning must be ≤{MAX_CONTENT_WARNING_LEN} characters"
            ));
            return ComposeIntent::None;
        }
        if let Err(msg) = self.parse_track() {
            self.error = Some(msg);
            return ComposeIntent::None;
        }
        if let Err(msg) = self.event_at(OffsetDateTime::now_utc()) {
            self.error = Some(msg);
            return ComposeIntent::None;
        }
        if !self.edit_changes_something() {
            self.error = Some("nothing changed · esc to cancel".into());
            return ComposeIntent::None;
        }
        self.submitting = true;
        self.error = None;
        ComposeIntent::Submit
    }

    /// Trimmed title to send, or `None` when empty / not applicable.
    pub fn title_to_send(&self) -> Option<String> {
        if !self.kind.has_title() {
            return None;
        }
        let t = self.title_input.trim();
        if t.is_empty() {
            None
        } else {
            Some(t.to_string())
        }
    }

    /// Trimmed content warning to post with a new entry, or `None` when blank
    /// or not applicable.
    pub fn content_warning_to_send(&self) -> Option<String> {
        if !self.kind.has_content_warning() {
            return None;
        }
        let w = self.warning_input.trim();
        (!w.is_empty()).then(|| w.to_string())
    }

    /// The jukebox track this screen would post, or `None` for no track.
    ///
    /// `Err` carries the message to show the user. Parsing is deliberately here
    /// rather than at submit time alone so the render can show the same error
    /// while they are still typing.
    pub fn parse_track(&self) -> Result<Option<Attachment>, String> {
        if !self.kind.has_attachment() {
            return Ok(None);
        }
        parse_track_line(&self.track_input)
    }

    /// The attachments to post with a new entry or reply.
    ///
    /// Empty for a screen with no track, which is what keeps `attachments` off
    /// the request entirely (§ Create Entry calls the field optional). Invalid
    /// input answers empty too; `try_submit` has already refused to get here.
    pub fn attachments_to_send(&self) -> Vec<Attachment> {
        match self.parse_track() {
            Ok(Some(track)) => vec![track],
            _ => Vec::new(),
        }
    }

    /// The event the fields describe, checked against § Events, or `None` when
    /// the title is blank. `now` is for the rule that a new start must be in
    /// the future, which on an edit applies only when the start changed
    /// (§ Edit Entry: a past start "is accepted only if it is the entry's
    /// current one").
    ///
    /// Times without an offset take the configured timezone; with none
    /// configured they are refused, since an event's time goes out to
    /// everyone and a guess would be wrong for all of them.
    pub fn event_at(&self, now: OffsetDateTime) -> Result<Option<Event>, String> {
        let rt = crate::config::get();
        let default = rt.tz_configured.then_some(rt.tz_offset);
        self.event_with(now, default)
    }

    /// [`Self::event_at`] with the default offset passed in, for tests: the
    /// runtime config is a process global set once.
    fn event_with(
        &self,
        now: OffsetDateTime,
        default_offset: Option<UtcOffset>,
    ) -> Result<Option<Event>, String> {
        if !self.kind.has_event() {
            return Ok(None);
        }
        // An event left as published is the published event, whatever this
        // client would make of its fields if they were typed in.
        if self.event_prefill.as_ref() == Some(&self.event_inputs()) {
            return Ok(self
                .kind
                .entry_original()
                .and_then(|original| original.event.clone()));
        }
        let title = self.event_title_input.trim();
        if title.is_empty() {
            return Ok(None);
        }
        if cs_api::text_len(title) > MAX_EVENT_TITLE_LEN {
            return Err(format!(
                "event title must be ≤{MAX_EVENT_TITLE_LEN} characters"
            ));
        }
        let start_text = self.event_start_input.trim();
        if start_text.is_empty() {
            return Err("an event needs a start: YYYY-MM-DD HH:MM".to_string());
        }
        let start = super::event::parse_event_time(start_text, default_offset)
            .map_err(|e| format!("event start: {e}"))?;
        let end_text = self.event_end_input.trim();
        let end = if end_text.is_empty() {
            None
        } else {
            Some(
                super::event::parse_event_end(end_text, start)
                    .map_err(|e| format!("event end: {e}"))?,
            )
        };
        let location = Some(self.event_where_input.trim().to_string()).filter(|l| !l.is_empty());
        if location
            .as_deref()
            .is_some_and(|l| cs_api::text_len(l) > MAX_EVENT_LOCATION_LEN)
        {
            return Err(format!(
                "event location must be ≤{MAX_EVENT_LOCATION_LEN} characters"
            ));
        }
        let link = Some(self.event_link_input.trim().to_string()).filter(|l| !l.is_empty());
        let event = Event {
            title: title.to_string(),
            location,
            link,
            start_at: start,
            end_at: end,
            utc_offset_minutes: cs_api::offset_minutes(start.offset()),
        };
        // An edit that keeps the published start may keep a past one.
        let unchanged_start = self
            .kind
            .entry_original()
            .and_then(|o| o.event.as_ref())
            .is_some_and(|o| o.start_at == event.start_at);
        let future_rule = (!unchanged_start).then_some(now);
        cs_api::validate_event(&event, future_rule).map_err(|e| validation_text(&e))?;
        Ok(Some(event))
    }

    /// The event fields as they stand, in the shape a prefill is kept in.
    fn event_inputs(&self) -> EventInputs {
        EventInputs {
            title: self.event_title_input.clone(),
            start: self.event_start_input.clone(),
            end: self.event_end_input.clone(),
            location: self.event_where_input.clone(),
            link: self.event_link_input.clone(),
        }
    }

    /// The entry to post for a [`ComposeKind::NewEntry`]: every field this
    /// screen collects, already validated by `try_submit`.
    pub fn new_entry_to_send(&self) -> NewEntry {
        NewEntry {
            content: self.content.clone(),
            title: self.title_to_send(),
            slug: self.slug_to_send(),
            topics: self.parse_topics(),
            is_public: self.is_public,
            is_nsfw: self.is_nsfw,
            content_warning: self.content_warning_to_send(),
            attachments: self.attachments_to_send(),
            replies_disabled: self.kind.has_replies_toggle() && self.replies_disabled,
            event: self.event_to_send(),
        }
    }

    /// The event to post with a new entry or guild thread. `None` for no event,
    /// and for one `try_submit` would have refused.
    pub fn event_to_send(&self) -> Option<Event> {
        self.event_at(OffsetDateTime::now_utc()).ok().flatten()
    }

    pub fn parse_topics(&self) -> Vec<String> {
        self.topics_input
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    }

    pub fn finish_submit(&mut self, result: Result<(), String>) {
        self.submitting = false;
        if let Err(msg) = result {
            self.error = Some(msg);
        }
    }

    /// The event section: the title row, then the four detail rows once there
    /// is a title. `rows` starts at the title.
    fn render_event_fields(&self, frame: &mut Frame<'_>, rows: &[Rect], theme: &Theme) {
        let focused_on = |f: ConfirmField| self.focused == f;
        let title_focused = focused_on(ConfirmField::EventTitle);
        if self.event_title_input.is_empty() && !title_focused {
            let had_event = self
                .kind
                .entry_original()
                .is_some_and(|original| original.event.is_some());
            let hint = if had_event {
                "(cleared: the event will be removed and attendees told)"
            } else {
                "(optional · type a title to add one)"
            };
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(EVENT_LABELS[0], theme.muted_style()),
                    Span::styled(hint, theme.muted_style()),
                ])),
                rows[0],
            );
        } else {
            self.render_text_field(
                frame,
                rows[0],
                theme,
                EVENT_LABELS[0],
                &self.event_title_input,
                title_focused,
            );
        }
        if !self.shows_event_details() {
            return;
        }
        let details = [
            (ConfirmField::EventStart, &self.event_start_input),
            (ConfirmField::EventEnd, &self.event_end_input),
            (ConfirmField::EventWhere, &self.event_where_input),
            (ConfirmField::EventLink, &self.event_link_input),
        ];
        for (i, (field, value)) in details.into_iter().enumerate() {
            if let Some(&area) = rows.get(1 + i) {
                self.render_text_field(
                    frame,
                    area,
                    theme,
                    EVENT_LABELS[1 + i],
                    value,
                    focused_on(field),
                );
            }
        }
    }

    /// What the status line says while an event field is focused: how to
    /// write a time, and which offset one without its own gets.
    fn event_hint(&self) -> Option<String> {
        let rt = crate::config::get();
        let zone = if rt.tz_configured {
            format!(
                "{} unless you add one",
                super::event::format_offset(rt.tz_offset)
            )
        } else {
            "add an offset like -05:00 (no timezone in the config)".to_string()
        };
        Some(match self.focused {
            ConfirmField::EventTitle => {
                "event title · blank = no event · tab for its time and place".to_string()
            }
            ConfirmField::EventStart => format!("YYYY-MM-DD HH:MM · {zone}"),
            ConfirmField::EventEnd => {
                "optional · HH:MM for the same day, or YYYY-MM-DD HH:MM".to_string()
            }
            ConfirmField::EventWhere => "optional · free text, max 100".to_string(),
            ConfirmField::EventLink => "optional · an https:// link".to_string(),
            ConfirmField::NoReplies => {
                "space: nobody can reply, you included · fixed once posted".to_string()
            }
            _ => return None,
        })
    }

    /// One single-line field: an optional inline label, then the value, with
    /// the caret window when focused.
    fn render_text_field(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        theme: &Theme,
        label: &'static str,
        value: &str,
        focused: bool,
    ) {
        let label_width = label.chars().count();
        let mut spans = Vec::new();
        if !label.is_empty() {
            let style = if focused {
                theme.accent_style()
            } else {
                theme.muted_style()
            };
            spans.push(Span::styled(label, style));
        }
        if focused {
            spans.extend(
                super::input::windowed_line(
                    value,
                    value.chars().count(),
                    (area.width as usize).saturating_sub(label_width),
                    theme,
                )
                .spans,
            );
        } else {
            spans.push(Span::styled(value.to_string(), theme.base()));
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    pub fn render(&self, frame: &mut Frame<'_>, area: Rect, theme: &Theme) {
        let title = self.kind.title();
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(theme.border_style())
            .title(Span::styled(title, theme.heading_style()));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        // Layout: optional [title label, title input] at top, then body preview,
        // then topics label, topics input, toggles, status.
        let mut constraints: Vec<Constraint> = Vec::new();
        let title_idx = if self.kind.has_title() {
            let idx = constraints.len();
            constraints.push(Constraint::Length(1)); // title label
            constraints.push(Constraint::Length(1)); // title input
            Some(idx)
        } else {
            None
        };
        // An edit shows its slug too, read-only, so the frozen slug is visible
        // rather than mysteriously missing.
        let slug_idx = if self.kind.has_slug() || self.kind.frozen_slug().is_some() {
            let idx = constraints.len();
            constraints.push(Constraint::Length(1)); // slug label
            constraints.push(Constraint::Length(1)); // slug input
            Some(idx)
        } else {
            None
        };
        let body_idx = constraints.len();
        // The preview gives way first on a short terminal: the body is edited
        // in the editor (Ctrl+E), and every field below it is a thing to fill.
        constraints.push(Constraint::Min(1)); // body preview
        let topics_label_idx = constraints.len();
        constraints.push(Constraint::Length(1)); // topics label / placeholder
        constraints.push(Constraint::Length(1)); // topics input / spacer
        let track_idx = if self.kind.has_attachment() {
            let idx = constraints.len();
            constraints.push(Constraint::Length(1)); // track label
            constraints.push(Constraint::Length(1)); // track input
            Some(idx)
        } else {
            None
        };
        // An entry whose attachment this screen cannot express says so on one
        // line, in place of the field it is not offering.
        let locked_note_idx = if track_idx.is_none() && self.kind.locked_attachment_note().is_some()
        {
            let idx = constraints.len();
            constraints.push(Constraint::Length(1));
            Some(idx)
        } else {
            None
        };
        let warning_idx = if self.kind.has_content_warning() {
            let idx = constraints.len();
            constraints.push(Constraint::Length(1)); // warning label
            constraints.push(Constraint::Length(1)); // warning input
            Some(idx)
        } else {
            None
        };
        // The event: one row for its title, then the four detail rows once the
        // title is filled in. Labels sit inline here, unlike the fields above,
        // so a post without an event pays one row for the option.
        let event_idx = if self.kind.has_event() {
            let idx = constraints.len();
            constraints.push(Constraint::Length(1)); // event title
            if self.shows_event_details() {
                for _ in 0..4 {
                    constraints.push(Constraint::Length(1)); // starts/ends/where/link
                }
            }
            Some(idx)
        } else {
            None
        };
        let toggles_idx = constraints.len();
        constraints.push(Constraint::Length(1)); // toggles
        let status_idx = constraints.len();
        constraints.push(Constraint::Length(1)); // status / error

        // With every event field open, a new entry needs 18 rows. An 80 by 24
        // terminal leaves this screen 22, less a border, so the blank margin
        // rows go before any field does.
        let needed: u16 = constraints
            .iter()
            .map(|c| match c {
                Constraint::Length(n) | Constraint::Min(n) => *n,
                _ => 0,
            })
            .sum();
        let vertical_margin = u16::from(inner.height >= needed + 2);
        let layout = Layout::default()
            .direction(Direction::Vertical)
            .horizontal_margin(1)
            .vertical_margin(vertical_margin)
            .constraints(constraints)
            .split(inner);

        // Title (entries only)
        if let Some(idx) = title_idx {
            let style = if self.focused == ConfirmField::Title {
                theme.accent_style()
            } else {
                theme.muted_style()
            };
            // On an entry that has a title, say what clearing the field does:
            // § Edit Entry reads an empty title as a removal.
            let label = if self
                .kind
                .entry_original()
                .is_some_and(|original| original.title.is_some())
            {
                "title (max 100 chars · clearing it removes the title)"
            } else {
                "title (optional, max 100 chars)"
            };
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(label, style))),
                layout[idx],
            );
            let title_area = layout[idx + 1];
            let title_line = if self.focused == ConfirmField::Title {
                super::input::windowed_line(
                    &self.title_input,
                    self.title_input.chars().count(),
                    title_area.width as usize,
                    theme,
                )
            } else {
                Line::from(Span::styled(self.title_input.clone(), theme.base()))
            };
            frame.render_widget(Paragraph::new(title_line), title_area);
        }

        // Slug (entries / guild threads), or the frozen one an edit displays.
        if let Some(idx) = slug_idx {
            if let Some(frozen) = self.kind.frozen_slug() {
                frame.render_widget(
                    Paragraph::new(Line::from(Span::styled(
                        "slug (fixed once published, so share links keep working)",
                        theme.muted_style(),
                    ))),
                    layout[idx],
                );
                frame.render_widget(
                    Paragraph::new(Line::from(Span::styled(
                        frozen.to_string(),
                        theme.muted_style(),
                    ))),
                    layout[idx + 1],
                );
            } else {
                let style = if self.focused == ConfirmField::Slug {
                    theme.accent_style()
                } else {
                    theme.muted_style()
                };
                frame.render_widget(
                    Paragraph::new(Line::from(Span::styled(
                        "slug (optional · a-z 0-9 - · blank = auto)",
                        style,
                    ))),
                    layout[idx],
                );
                let slug_area = layout[idx + 1];
                let slug_line = if self.focused == ConfirmField::Slug {
                    super::input::windowed_line(
                        &self.slug_input,
                        self.slug_input.chars().count(),
                        slug_area.width as usize,
                        theme,
                    )
                } else {
                    Line::from(Span::styled(self.slug_input.clone(), theme.base()))
                };
                frame.render_widget(Paragraph::new(slug_line), slug_area);
            }
        }

        // Body preview
        let body: Vec<Line<'_>> = self
            .content
            .lines()
            .map(|l| Line::from(Span::styled(l, theme.base())))
            .collect();
        super::hyperlink::render_linked_paragraph(frame, layout[body_idx], &body, 0, false);

        // Topics
        if self.kind.has_topics() {
            let topics_style = if self.focused == ConfirmField::Topics {
                theme.accent_style()
            } else {
                theme.muted_style()
            };
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    "topics (comma-separated, max 3, lowercase)",
                    topics_style,
                ))),
                layout[topics_label_idx],
            );
            let topics_area = layout[topics_label_idx + 1];
            let topics_line = if self.focused == ConfirmField::Topics {
                super::input::windowed_line(
                    &self.topics_input,
                    self.topics_input.chars().count(),
                    topics_area.width as usize,
                    theme,
                )
            } else {
                Line::from(Span::styled(self.topics_input.clone(), theme.base()))
            };
            frame.render_widget(Paragraph::new(topics_line), topics_area);
        } else {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    "replies cannot have topics or visibility flags",
                    theme.muted_style(),
                ))),
                layout[topics_label_idx],
            );
        }

        // Track (entries, replies, and edits of entries that carry no
        // attachment this screen cannot express).
        if let Some(idx) = track_idx {
            let focused = self.focused == ConfirmField::Track;
            let style = if focused {
                theme.accent_style()
            } else {
                theme.muted_style()
            };
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    "track (optional · youtube url | artist | title | genre)",
                    style,
                ))),
                layout[idx],
            );
            let track_area = layout[idx + 1];
            let track_line = if focused {
                super::input::windowed_line(
                    &self.track_input,
                    self.track_input.chars().count(),
                    track_area.width as usize,
                    theme,
                )
            } else {
                Line::from(Span::styled(self.track_input.clone(), theme.base()))
            };
            frame.render_widget(Paragraph::new(track_line), track_area);
        }
        if let (Some(idx), Some(note)) = (locked_note_idx, self.kind.locked_attachment_note()) {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(note, theme.muted_style()))),
                layout[idx],
            );
        }

        // Content warning (entries only)
        if let Some(idx) = warning_idx {
            let focused = self.focused == ConfirmField::Warning;
            let style = if focused {
                theme.accent_style()
            } else {
                theme.muted_style()
            };
            let label = if self
                .kind
                .entry_original()
                .is_some_and(|original| original.content_warning.is_some())
            {
                "content warning (max 60 chars · clearing it removes the warning)"
            } else {
                "content warning (optional, max 60 chars · readers see CW: <this> first)"
            };
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(label, style))),
                layout[idx],
            );
            let warning_area = layout[idx + 1];
            let warning_line = if focused {
                super::input::windowed_line(
                    &self.warning_input,
                    self.warning_input.chars().count(),
                    warning_area.width as usize,
                    theme,
                )
            } else {
                Line::from(Span::styled(self.warning_input.clone(), theme.base()))
            };
            frame.render_widget(Paragraph::new(warning_line), warning_area);
        }

        if let Some(idx) = event_idx {
            self.render_event_fields(frame, &layout[idx..], theme);
        }

        // Toggles (entries only)
        if self.kind.has_visibility_toggles() {
            let marker = |on: bool| if on { "[x]" } else { "[ ]" };
            let style_for = |field: ConfirmField| {
                if self.focused == field {
                    theme.accent_style()
                } else {
                    theme.muted_style()
                }
            };
            let mut spans = vec![
                Span::styled(
                    format!("{} public", marker(self.is_public)),
                    style_for(ConfirmField::Public),
                ),
                Span::raw("   "),
                Span::styled(
                    format!("{} NSFW", marker(self.is_nsfw)),
                    style_for(ConfirmField::Nsfw),
                ),
            ];
            if self.kind.has_replies_toggle() {
                spans.push(Span::raw("   "));
                spans.push(Span::styled(
                    format!("{} no replies", marker(self.replies_disabled)),
                    style_for(ConfirmField::NoReplies),
                ));
            } else if self
                .kind
                .entry_original()
                .is_some_and(|original| original.replies_disabled)
            {
                spans.push(Span::raw("   "));
                spans.push(Span::styled(
                    "replies are off (fixed once posted)",
                    theme.muted_style(),
                ));
            }
            frame.render_widget(Paragraph::new(Line::from(spans)), layout[toggles_idx]);
        }

        // Status / error
        let status: Line<'_> = if self.submitting {
            Line::from(Span::styled("submitting…", theme.accent_style()))
        } else if let Some(msg) = &self.error {
            Line::from(Span::styled(msg.clone(), theme.error_style()))
        } else if let Some(hint) = self.event_hint() {
            Line::from(Span::styled(hint, theme.muted_style()))
        } else {
            Line::from(Span::styled(
                "tab focus · space toggle · ctrl+e edit body · enter/ctrl+d submit · esc cancel",
                theme.muted_style(),
            ))
        };
        frame.render_widget(Paragraph::new(status), layout[status_idx]);
    }
}

/// Whether two bodies read the same: line endings and trailing line breaks
/// aside, which an editor changes without being asked. An external one ends the
/// file with a newline, and the built-in one keeps every break as `\n`, so
/// opening a post and closing it again used to publish an edit.
fn same_text(a: &str, b: &str) -> bool {
    let plain = |s: &str| {
        super::input::normalize_line_breaks(s)
            .trim_end_matches('\n')
            .to_string()
    };
    plain(a) == plain(b)
}

/// What a local validation refusal from cs-api says, without the
/// "configuration problem:" that `user_message` puts in front of a
/// `Config` error: here it is the form that is wrong, not the config file.
fn validation_text(e: &cs_api::ApiError) -> String {
    match e {
        cs_api::ApiError::Config(message) => message.clone(),
        other => other.user_message(),
    }
}

/// The inline labels of the event rows: title, starts, ends, where, link.
/// One width, so the values line up.
const EVENT_LABELS: [&str; 5] = [
    "event    ",
    "  starts ",
    "  ends   ",
    "  where  ",
    "  link   ",
];

/// The event fields of an entry being edited, as the compose screen shows
/// them: times written back at the author's offset, spelled out, so they read
/// back as the same instants whatever timezone the editor has configured.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct EventInputs {
    title: String,
    start: String,
    end: String,
    location: String,
    link: String,
}

impl EventInputs {
    fn from_event(event: &Event) -> Self {
        let offset = event.author_offset();
        Self {
            title: event.title.clone(),
            start: super::event::format_event_input(event.start_at, offset),
            end: event
                .end_at
                .map(|t| super::event::format_event_input(t, offset))
                .unwrap_or_default(),
            location: event.location.clone().unwrap_or_default(),
            link: event.link.clone().unwrap_or_default(),
        }
    }
}

/// Parse a `url | artist | title | genre` line into the one attachment an entry
/// or reply may carry (v0.8.10 § Create Entry).
///
/// The pipe-separated shape mirrors the `/song` command (§ Commands), which is
/// the syntax a cs-tui user already has for this. It differs in one place: on a
/// post all four parts are required, where `/song` lets the genre be omitted.
/// Saying so is the whole reason this refuses a three-part line rather than
/// quietly sending a blank genre for the server to reject.
///
/// `Ok(None)` for a blank line — no track, which is not an error.
fn parse_track_line(input: &str) -> Result<Option<Attachment>, String> {
    let line = input.trim();
    if line.is_empty() {
        return Ok(None);
    }
    let parts: Vec<&str> = line.split('|').map(str::trim).collect();
    let [src, artist, title, genre] = parts.as_slice() else {
        return Err(format!(
            "track needs url | artist | title | genre ({} part{} given)",
            parts.len(),
            if parts.len() == 1 { "" } else { "s" }
        ));
    };
    for (label, value) in [
        ("url", src),
        ("artist", artist),
        ("title", title),
        ("genre", genre),
    ] {
        if value.is_empty() {
            return Err(format!("track {label} cannot be empty"));
        }
    }
    for (label, value, max) in [
        ("artist", artist, MAX_AUDIO_ARTIST_LEN),
        ("title", title, MAX_AUDIO_TITLE_LEN),
        ("genre", genre, MAX_AUDIO_GENRE_LEN),
    ] {
        if cs_api::text_len(value) > max {
            return Err(format!("track {label} must be ≤{max} characters"));
        }
    }
    if genre.chars().any(char::is_uppercase) {
        return Err("track genre must be lowercase".into());
    }
    let track = Attachment::audio(*src, *artist, *title, *genre);
    // The crate owns the rule about what a valid src is; going through it here
    // means the composer and the API layer cannot disagree about it.
    cs_api::validate_write_attachments(std::slice::from_ref(&track))
        .map_err(|e| validation_text(&e))?;
    Ok(Some(track))
}

#[derive(Debug, thiserror::Error)]
pub enum ComposeError {
    #[error("editor exited with failure")]
    EditorFailed,
    #[error("io: {0}")]
    Io(#[from] io::Error),
}

/// Suspend the ratatui terminal, run the configured external editor on a
/// tempfile pre-filled with `initial`, restore the terminal, and return the
/// final file contents.
///
/// Only reached when the user set `editor` in their config (the built-in editor
/// is the default). The implicit `$VISUAL`/`$EDITOR` fallback was removed: an
/// environment editor that GUI-forks or is missing silently aborted the compose
/// flow, so shelling out is now opt-in. `nano` remains a last-resort default if
/// the config value is somehow empty.
///
/// This must run on a blocking thread (use `tokio::task::spawn_blocking`) so
/// the tokio runtime stays responsive — but in practice the editor owns the TTY
/// while it's open, so no other terminal I/O happens.
pub fn launch_editor(initial: &str, suffix: &str) -> Result<String, ComposeError> {
    let editor = crate::config::get()
        .editor
        .clone()
        .unwrap_or_else(|| "nano".to_string());
    let path = tmp_compose_path(suffix);
    write_private(&path, initial)?;

    suspend_terminal()?;
    let status = editor_command(&editor, &path).status();
    let restore_result = resume_terminal();

    let status = match status {
        Ok(status) => status,
        Err(e) => {
            // Spawning failed (no such program): the draft file would
            // otherwise be left behind in the temp directory.
            let _ = fs::remove_file(&path);
            return Err(e.into());
        }
    };
    restore_result?;
    if !status.success() {
        let _ = fs::remove_file(&path);
        return Err(ComposeError::EditorFailed);
    }

    let content = fs::read_to_string(&path)?;
    let _ = fs::remove_file(&path);
    Ok(content)
}

/// The command that opens `path` in `editor`.
///
/// Split on whitespace like the `browser` setting, so the template's own
/// suggestions work: `code --wait` and `subl -w` used to be spawned as a
/// program literally named `code --wait`, which never exists. There is no
/// shell, so nothing else is interpreted. A blank value falls back to `nano`.
fn editor_command(editor: &str, path: &Path) -> Command {
    let mut parts = editor.split_whitespace();
    let mut cmd = Command::new(parts.next().unwrap_or("nano"));
    cmd.args(parts).arg(path);
    cmd
}

/// Write the draft readable by its owner only.
///
/// It sits in the shared temp directory while the editor has it, and a draft
/// (a private journal note, an unsent message) is nobody else's business.
/// `create_new` also refuses to follow a file someone planted at the name.
fn write_private(path: &Path, contents: &str) -> io::Result<()> {
    use std::io::Write;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(contents.as_bytes())
}

fn tmp_compose_path(suffix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    std::env::temp_dir().join(format!("cs-tui-compose-{pid}-{nanos}{suffix}"))
}

fn suspend_terminal() -> Result<(), io::Error> {
    let mut out = io::stdout();
    // Hand the external editor a clean terminal: it manages its own bracketed
    // paste, and would otherwise leave ours in an unknown state on exit.
    execute!(out, crossterm::event::DisableBracketedPaste)?;
    // Mouse reports would otherwise arrive in the editor as typed text.
    if crate::mouse::is_captured() {
        crate::mouse::write_reporting(false);
    }
    execute!(out, LeaveAlternateScreen)?;
    disable_raw_mode()?;
    Ok(())
}

fn resume_terminal() -> Result<(), io::Error> {
    enable_raw_mode()?;
    let mut out = io::stdout();
    execute!(out, EnterAlternateScreen)?;
    // Re-assert bracketed paste: most editors reset it on exit, which would
    // otherwise silently break the app's multi-line paste handling for the rest
    // of the session.
    execute!(out, crossterm::event::EnableBracketedPaste)?;
    // Back on, whatever the editor left behind on exit.
    if crate::mouse::is_captured() {
        crate::mouse::write_reporting(true);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEventKind, KeyEventState};

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            state: KeyEventState::empty(),
        }
    }

    #[test]
    fn an_editor_setting_with_arguments_is_split() {
        let path = Path::new("/tmp/draft.md");
        let cmd = editor_command("code --wait", path);
        assert_eq!(cmd.get_program(), "code");
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args, vec!["--wait", "/tmp/draft.md"]);
        let cmd = editor_command("   ", path);
        assert_eq!(cmd.get_program(), "nano");
    }

    #[cfg(unix)]
    #[test]
    fn a_draft_file_is_readable_by_its_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("cs-tui-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("draft.md");
        let _ = fs::remove_file(&path);
        write_private(&path, "secret").unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(
            write_private(&path, "again").is_err(),
            "an existing file is never written through"
        );
        let _ = fs::remove_file(&path);
        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn parse_topics_splits_and_trims() {
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "hi".into());
        s.topics_input = "  music ,linux, ,2026 ".into();
        let topics = s.parse_topics();
        assert_eq!(topics, vec!["music", "linux", "2026"]);
    }

    #[test]
    fn empty_content_blocks_submit() {
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "   ".into());
        let intent = s.handle_key(key(KeyCode::Enter, KeyModifiers::empty()));
        assert_eq!(intent, ComposeIntent::None);
        assert!(s.error.is_some());
        assert!(!s.submitting);
    }

    #[test]
    fn submit_with_valid_content_sets_submitting() {
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "hello".into());
        let intent = s.handle_key(key(KeyCode::Enter, KeyModifiers::empty()));
        assert_eq!(intent, ComposeIntent::Submit);
        assert!(s.submitting);
    }

    #[test]
    fn invalid_topic_rejected() {
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "hi".into());
        s.topics_input = "Music".into();
        let intent = s.handle_key(key(KeyCode::Enter, KeyModifiers::empty()));
        assert_eq!(intent, ComposeIntent::None);
        assert!(s.error.as_deref().unwrap().contains("Music"));
    }

    #[test]
    fn too_many_topics_rejected() {
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "hi".into());
        s.topics_input = "a,b,c,d".into();
        let intent = s.handle_key(key(KeyCode::Enter, KeyModifiers::empty()));
        assert_eq!(intent, ComposeIntent::None);
        assert!(s.error.as_deref().unwrap().contains("3"));
    }

    #[test]
    fn ctrl_c_quits() {
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "hi".into());
        let intent = s.handle_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(intent, ComposeIntent::Quit);
    }

    #[test]
    fn space_toggles_public_when_focused() {
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "hi".into());
        s.focused = ConfirmField::Public;
        s.handle_key(key(KeyCode::Char(' '), KeyModifiers::empty()));
        assert!(s.is_public);
        s.handle_key(key(KeyCode::Char(' '), KeyModifiers::empty()));
        assert!(!s.is_public);
    }

    #[test]
    fn typing_appends_to_topics_when_focused() {
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "hi".into());
        s.focused = ConfirmField::Topics;
        s.handle_key(key(KeyCode::Char('m'), KeyModifiers::empty()));
        s.handle_key(key(KeyCode::Char('u'), KeyModifiers::empty()));
        assert_eq!(s.topics_input, "mu");
    }

    #[test]
    fn tab_cycles_focus_for_entry() {
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "hi".into());
        // New default for entries is Title (v0.3.7+).
        assert_eq!(s.focused, ConfirmField::Title);
        s.handle_key(key(KeyCode::Tab, KeyModifiers::empty()));
        assert_eq!(s.focused, ConfirmField::Slug);
        s.handle_key(key(KeyCode::Tab, KeyModifiers::empty()));
        assert_eq!(s.focused, ConfirmField::Topics);
        s.handle_key(key(KeyCode::Tab, KeyModifiers::empty()));
        assert_eq!(s.focused, ConfirmField::Track, "v0.8.10 § Create Entry");
        s.handle_key(key(KeyCode::Tab, KeyModifiers::empty()));
        assert_eq!(s.focused, ConfirmField::Warning, "v0.9.0 § Create Entry");
        s.handle_key(key(KeyCode::Tab, KeyModifiers::empty()));
        assert_eq!(s.focused, ConfirmField::EventTitle, "v0.9.8 § Events");
        // No event title yet, so its four detail fields are skipped.
        s.handle_key(key(KeyCode::Tab, KeyModifiers::empty()));
        assert_eq!(s.focused, ConfirmField::Public);
        s.handle_key(key(KeyCode::Tab, KeyModifiers::empty()));
        assert_eq!(s.focused, ConfirmField::Nsfw);
        s.handle_key(key(KeyCode::Tab, KeyModifiers::empty()));
        assert_eq!(s.focused, ConfirmField::NoReplies, "v0.9.8 repliesDisabled");
        s.handle_key(key(KeyCode::Tab, KeyModifiers::empty()));
        assert_eq!(s.focused, ConfirmField::Title);
    }

    #[test]
    fn slug_input_accepts_typing_and_validates() {
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "hi".into());
        s.focused = ConfirmField::Slug;
        for c in "my-post".chars() {
            s.handle_key(key(KeyCode::Char(c), KeyModifiers::empty()));
        }
        assert_eq!(s.slug_to_send().as_deref(), Some("my-post"));

        // An invalid slug is rejected at submit with a clear message.
        s.slug_input = "Bad Slug!".into();
        let intent = s.handle_key(key(KeyCode::Enter, KeyModifiers::empty()));
        assert_eq!(intent, ComposeIntent::None);
        assert!(s.error.as_deref().unwrap_or_default().contains("slug"));
    }

    #[test]
    fn ctrl_e_requests_re_edit() {
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "body".into());
        assert_eq!(
            s.handle_key(key(KeyCode::Char('e'), KeyModifiers::CONTROL)),
            ComposeIntent::Edit
        );
    }

    #[test]
    fn plain_e_types_into_a_text_field_not_re_edit() {
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "body".into());
        s.focused = ConfirmField::Title;
        assert_eq!(
            s.handle_key(key(KeyCode::Char('e'), KeyModifiers::empty())),
            ComposeIntent::None
        );
        assert_eq!(s.title_input, "e");
    }

    #[test]
    fn title_input_accepts_typing() {
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "hi".into());
        assert_eq!(s.focused, ConfirmField::Title);
        s.handle_key(key(KeyCode::Char('H'), KeyModifiers::empty()));
        s.handle_key(key(KeyCode::Char('i'), KeyModifiers::empty()));
        assert_eq!(s.title_input, "Hi");
        assert_eq!(s.title_to_send().as_deref(), Some("Hi"));
    }

    #[test]
    fn empty_title_sends_none() {
        let s = ComposeScreen::new(ComposeKind::NewEntry, "hi".into());
        assert!(s.title_to_send().is_none());
    }

    #[test]
    fn title_to_send_is_none_for_reply() {
        let mut s = ComposeScreen::new(
            ComposeKind::Reply {
                post_id: "p".into(),
                parent_reply_id: None,
            },
            "hi".into(),
        );
        s.title_input = "Ignored".into();
        assert!(s.title_to_send().is_none());
    }

    #[test]
    fn title_over_100_chars_rejected() {
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "body".into());
        s.title_input = "x".repeat(101);
        let intent = s.handle_key(key(KeyCode::Enter, KeyModifiers::empty()));
        assert_eq!(intent, ComposeIntent::None);
        assert!(s.error.is_some());
    }

    #[test]
    fn a_reply_has_a_track_field_and_nothing_else() {
        // A reply has no topics or visibility flags, but v0.8.10 § Create Reply
        // gave it the same one attachment an entry takes — so the screen opens
        // on the field it actually has, not on a topics box it will never show.
        let mut s = ComposeScreen::new(
            ComposeKind::Reply {
                post_id: "p1".into(),
                parent_reply_id: None,
            },
            "hi".into(),
        );
        assert_eq!(s.focused, ConfirmField::Track);
        assert!(!s.kind.has_topics());
        // One field, so Tab stays put.
        s.handle_key(key(KeyCode::Tab, KeyModifiers::empty()));
        assert_eq!(s.focused, ConfirmField::Track);
    }

    // ---- editing a published entry / reply (v0.8.4 § Edit Entry, § Edit Reply)

    /// A published entry with every editable field set, so a prefill that drops
    /// one is visible.
    fn published_entry(title: Option<&str>) -> Entry {
        Entry {
            post_id: "p1".into(),
            content: "original body".into(),
            title: title.map(str::to_string),
            slug: Some("original-slug".into()),
            topics: vec!["music".into(), "linux".into()],
            is_public: true,
            is_nsfw: true,
            ..Default::default()
        }
    }

    fn published_reply() -> Reply {
        Reply {
            reply_id: "r1".into(),
            post_id: "p1".into(),
            content: "original reply".into(),
            ..Default::default()
        }
    }

    // ---- events and replies-off (v0.9.8 § Events, § Create Entry) ----------

    const NOW: OffsetDateTime = time::macros::datetime!(2026-12-20 12:00 UTC);

    fn type_into(s: &mut ComposeScreen, field: ConfirmField, text: &str) {
        s.focused = field;
        for c in text.chars() {
            s.handle_key(key(KeyCode::Char(c), KeyModifiers::empty()));
        }
    }

    fn party() -> Event {
        Event {
            title: "Listening party".into(),
            location: Some("cIRC #music".into()),
            link: None,
            start_at: time::macros::datetime!(2026-12-24 19:00 +01:00),
            end_at: Some(time::macros::datetime!(2026-12-24 22:00 +01:00)),
            utc_offset_minutes: 60,
        }
    }

    fn edit_of_party() -> ComposeScreen {
        let mut entry = published_entry(Some("Old Title"));
        entry.topics.push(cs_api::EVENTS_TOPIC.into());
        entry.event = Some(party());
        ComposeScreen::from_entry(&entry, "original body".into())
    }

    #[test]
    fn typing_an_event_title_offers_its_time_and_place() {
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "hi".into());
        type_into(&mut s, ConfirmField::EventTitle, "Listening party");
        s.handle_key(key(KeyCode::Tab, KeyModifiers::empty()));
        assert_eq!(s.focused, ConfirmField::EventStart);
        for want in [
            ConfirmField::EventEnd,
            ConfirmField::EventWhere,
            ConfirmField::EventLink,
            ConfirmField::Public,
        ] {
            s.handle_key(key(KeyCode::Tab, KeyModifiers::empty()));
            assert_eq!(s.focused, want);
        }
    }

    #[test]
    fn a_blank_event_title_is_no_event() {
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "hi".into());
        s.event_start_input = "2026-12-24 19:00 +01:00".into();
        assert_eq!(s.event_with(NOW, None), Ok(None));
    }

    #[test]
    fn the_fields_become_the_documented_event() {
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "hi".into());
        s.event_title_input = " Listening party ".into();
        s.event_start_input = "2026-12-24 19:00 +01:00".into();
        s.event_end_input = "22:00".into();
        s.event_where_input = "cIRC #music".into();
        assert_eq!(s.event_with(NOW, None), Ok(Some(party())));

        // The configured zone fills in a missing offset, and becomes the
        // author's offset on the wire.
        s.event_start_input = "2026-12-24 13:00".into();
        let e = s
            .event_with(NOW, Some(UtcOffset::from_hms(-5, 0, 0).unwrap()))
            .unwrap()
            .unwrap();
        assert_eq!(e.utc_offset_minutes, -300);
        assert_eq!(e.start_at, time::macros::datetime!(2026-12-24 18:00 UTC));
    }

    #[test]
    fn an_event_is_refused_with_a_reason_the_form_can_show() {
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "hi".into());
        s.event_title_input = "Party".into();
        let no_start = s.event_with(NOW, None).unwrap_err();
        assert!(no_start.contains("needs a start"), "{no_start}");

        s.event_start_input = "2026-12-24 19:00".into();
        let no_zone = s.event_with(NOW, None).unwrap_err();
        assert!(no_zone.contains("offset"), "{no_zone}");

        s.event_start_input = "2026-12-01 19:00 +00:00".into();
        let past = s.event_with(NOW, None).unwrap_err();
        assert!(past.contains("future"), "{past}");

        s.event_start_input = "2026-12-24 19:00 +00:00".into();
        s.event_link_input = "http://example.com".into();
        let link = s.event_with(NOW, None).unwrap_err();
        assert!(link.contains("https"), "{link}");

        s.event_link_input.clear();
        s.event_end_input = "nonsense".into();
        let end = s.event_with(NOW, None).unwrap_err();
        assert!(end.starts_with("event end"), "{end}");
    }

    #[test]
    fn a_new_entry_carries_the_replies_switch_and_its_event() {
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "hi".into());
        s.focused = ConfirmField::NoReplies;
        s.handle_key(key(KeyCode::Char(' '), KeyModifiers::empty()));
        assert!(s.replies_disabled);
        let entry = s.new_entry_to_send();
        assert!(entry.replies_disabled);
        assert_eq!(entry.content, "hi");
    }

    #[test]
    fn only_a_new_entry_can_turn_replies_off() {
        let mut thread = ComposeScreen::new(
            ComposeKind::GuildThread {
                guild_slug: "g".into(),
            },
            "hi".into(),
        );
        thread.focused = ConfirmField::NoReplies;
        thread.handle_key(key(KeyCode::Char(' '), KeyModifiers::empty()));
        assert!(!thread.new_entry_to_send().replies_disabled);
        assert!(!thread.focus_order().contains(&ConfirmField::NoReplies));
    }

    #[test]
    fn the_events_topic_never_counts_against_the_three() {
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "hi".into());
        s.topics_input = "music, art, film, events".into();
        assert_eq!(
            s.handle_key(key(KeyCode::Enter, KeyModifiers::empty())),
            ComposeIntent::Submit,
            "{:?}",
            s.error
        );
    }

    #[test]
    fn an_edit_prefills_the_event_and_leaves_it_alone_when_untouched() {
        let s = edit_of_party();
        assert_eq!(s.event_title_input, "Listening party");
        assert_eq!(s.event_start_input, "2026-12-24 19:00 +01:00");
        assert_eq!(s.event_end_input, "2026-12-24 22:00 +01:00");
        assert_eq!(
            s.topics_input, "music, linux",
            "the server's topic stays out"
        );
        let edit = s.entry_edit().unwrap();
        assert!(edit.event.is_skip(), "{edit:?}");
        assert_eq!(edit.topics, None, "events is not the author's to drop");
    }

    #[test]
    fn clearing_the_event_title_removes_the_event() {
        let mut s = edit_of_party();
        s.event_title_input.clear();
        assert_eq!(s.entry_edit().unwrap().event, Patch::Clear);
    }

    #[test]
    fn changing_the_event_sends_the_whole_new_one() {
        let mut s = edit_of_party();
        s.event_where_input = "cIRC #lobby".into();
        match s.entry_edit().unwrap().event {
            Patch::Set(e) => {
                assert_eq!(e.location.as_deref(), Some("cIRC #lobby"));
                assert_eq!(e.start_at, party().start_at);
            }
            other => panic!("expected Set, got {other:?}"),
        }
    }

    #[test]
    fn an_underway_event_can_still_be_edited_if_its_start_stays() {
        let mut s = edit_of_party();
        s.event_where_input = "moved rooms".into();
        let during = time::macros::datetime!(2026-12-24 20:00 +01:00);
        assert!(
            s.event_with(during, None).is_ok(),
            "a kept past start is allowed"
        );
        s.event_start_input = "2026-12-24 19:30 +01:00".into();
        assert!(
            s.event_with(during, None).is_err(),
            "a moved start has to be in the future"
        );
    }

    #[test]
    fn an_edit_shows_that_replies_are_off() {
        let mut entry = published_entry(None);
        entry.replies_disabled = true;
        let out = render_to_string(&ComposeScreen::from_entry(&entry, "b".into()));
        assert!(out.contains("replies are off"), "{out}");
    }

    fn render_at(s: &ComposeScreen, width: u16, height: u16) -> String {
        let theme = Theme::cyber();
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|f| s.render(f, f.area(), &theme)).unwrap();
        let buf = terminal.backend().buffer();
        (0..height)
            .map(|y| (0..width).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn every_event_row_fits_an_80_by_24_terminal() {
        // 24 rows less the tab bar and the now-playing bar leave the screen 22.
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "hi".into());
        s.track_input = "TRACKFIELD".into();
        s.warning_input = "WARNFIELD".into();
        type_into(&mut s, ConfirmField::EventTitle, "PARTYTITLE");
        s.event_start_input = "STARTFIELD".into();
        s.event_end_input = "ENDFIELD".into();
        s.event_where_input = "WHEREFIELD".into();
        s.event_link_input = "LINKFIELD".into();
        let out = render_at(&s, 80, 22);
        for field in [
            "PARTYTITLE",
            "STARTFIELD",
            "ENDFIELD",
            "WHEREFIELD",
            "LINKFIELD",
            "TRACKFIELD",
            "WARNFIELD",
            "public",
        ] {
            assert!(out.contains(field), "{field} missing:\n{out}");
        }
    }

    #[test]
    fn the_replies_toggle_is_visible_on_a_narrow_terminal() {
        let out = render_at(
            &ComposeScreen::new(ComposeKind::NewEntry, "hi".into()),
            50,
            24,
        );
        assert!(out.contains("no replies"), "{out}");
    }

    #[test]
    fn an_untouched_event_never_blocks_or_joins_an_edit() {
        // Stored values this client would refuse if typed: a start with
        // seconds that is already under way, a title with a trailing space and
        // a link this client does not accept. Left alone, none of them may
        // stop an edit of something else, or be sent back.
        let mut entry = published_entry(Some("Old Title"));
        entry.event = Some(Event {
            title: "Party ".into(),
            location: Some(String::new()),
            link: Some("http://old.example".into()),
            start_at: OffsetDateTime::now_utc() - time::Duration::seconds(90),
            end_at: Some(OffsetDateTime::now_utc() + time::Duration::hours(2)),
            utc_offset_minutes: 0,
        });
        let mut s = ComposeScreen::from_entry(&entry, "original body".into());
        s.title_input = "New Title".into();
        assert_eq!(
            s.handle_key(key(KeyCode::Enter, KeyModifiers::empty())),
            ComposeIntent::Submit,
            "{:?}",
            s.error
        );
        assert!(s.entry_edit().unwrap().event.is_skip());
    }

    #[test]
    fn a_topic_needs_only_to_be_lowercase() {
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "hi".into());
        s.topics_input = "hip-hop, café".into();
        assert_eq!(
            s.handle_key(key(KeyCode::Enter, KeyModifiers::empty())),
            ComposeIntent::Submit,
            "{:?}",
            s.error
        );
    }

    #[test]
    fn published_topics_left_alone_never_block_an_edit() {
        // Whatever the server once accepted is not this client's to judge
        // when the edit does not send it.
        let mut entry = published_entry(Some("Old Title"));
        entry.topics = vec!["Shouty".into()];
        let mut s = ComposeScreen::from_entry(&entry, "a new body".into());
        assert_eq!(
            s.handle_key(key(KeyCode::Enter, KeyModifiers::empty())),
            ComposeIntent::Submit,
            "{:?}",
            s.error
        );
        assert_eq!(s.entry_edit().unwrap().topics, None);
    }

    #[test]
    fn an_event_refusal_reads_as_what_is_wrong() {
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "hi".into());
        s.event_title_input = "Party".into();
        s.event_start_input = "2026-12-01 19:00 +00:00".into();
        let err = s.event_with(NOW, None).unwrap_err();
        assert!(!err.contains("configuration"), "{err}");
        s.track_input = "not a url | a | b | c".into();
        let err = s.parse_track().unwrap_err();
        assert!(!err.contains("configuration"), "{err}");
    }

    #[test]
    fn the_event_row_costs_one_line_until_it_has_a_title() {
        let out = render_to_string(&ComposeScreen::new(ComposeKind::NewEntry, "hi".into()));
        assert!(out.contains("type a title to add one"), "{out}");
        assert!(!out.contains("starts"));
        assert!(out.contains("no replies"));

        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "hi".into());
        type_into(&mut s, ConfirmField::EventTitle, "Party");
        let out = render_to_string(&s);
        assert!(out.contains("starts"), "{out}");
        assert!(out.contains("where"));
        assert!(
            out.contains("blank = no event"),
            "the focused field's hint: {out}"
        );
    }

    // ---- the jukebox track (v0.8.10 § Create Entry, § Create Reply) --------

    fn track(src: &str) -> Attachment {
        Attachment::audio(src, "Artist", "Title", "synthwave")
    }

    #[test]
    fn a_blank_track_field_is_no_track_rather_than_an_error() {
        let s = ComposeScreen::new(ComposeKind::NewEntry, "hi".into());
        assert_eq!(s.parse_track(), Ok(None));
        assert!(s.attachments_to_send().is_empty());
    }

    #[test]
    fn a_track_line_parses_into_the_one_attachment_the_api_takes() {
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "hi".into());
        s.track_input = " https://youtu.be/abc | Artist | Title | synthwave ".into();
        assert_eq!(s.parse_track(), Ok(Some(track("https://youtu.be/abc"))));
        assert_eq!(s.attachments_to_send(), vec![track("https://youtu.be/abc")]);
    }

    #[test]
    fn a_track_line_reports_what_is_wrong_with_it() {
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "hi".into());

        // Unlike `/song`, a post needs all four parts (§ Create Entry: artist,
        // title and genre "are all required").
        s.track_input = "https://youtu.be/abc | Artist | Title".into();
        assert!(s.parse_track().unwrap_err().contains("url | artist"));

        s.track_input = "https://youtu.be/abc |  | Title | synthwave".into();
        assert!(s.parse_track().unwrap_err().contains("artist"));

        s.track_input = "https://youtu.be/abc | Artist | Title | Synthwave".into();
        assert!(s.parse_track().unwrap_err().contains("lowercase"));

        s.track_input = "https://vimeo.com/1 | Artist | Title | synthwave".into();
        assert!(s
            .parse_track()
            .unwrap_err()
            .to_lowercase()
            .contains("youtube"));

        s.track_input = format!("https://youtu.be/abc | {} | T | g", "a".repeat(101));
        assert!(s.parse_track().unwrap_err().contains("≤100"));
    }

    #[test]
    fn an_unparseable_track_blocks_the_submit() {
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "hi".into());
        s.track_input = "not a track line".into();
        assert_eq!(
            s.handle_key(key(KeyCode::Enter, KeyModifiers::empty())),
            ComposeIntent::None
        );
        assert!(s.error.is_some(), "the reason has to be on screen");
        assert!(!s.submitting);
    }

    #[test]
    fn a_kind_with_no_attachment_field_never_sends_one() {
        // Notes are not posts, and § Create Guild Thread documents no
        // `attachments` field, so a stray value in the buffer must not travel.
        for kind in [
            ComposeKind::NewNote,
            ComposeKind::GuildThread {
                guild_slug: "night-owls".into(),
            },
        ] {
            let mut s = ComposeScreen::new(kind, "hi".into());
            s.track_input = "https://youtu.be/abc | Artist | Title | synthwave".into();
            assert_eq!(s.parse_track(), Ok(None));
            assert!(s.attachments_to_send().is_empty());
        }
    }

    #[test]
    fn an_edit_prefills_the_published_track_and_leaves_it_alone() {
        let mut entry = published_entry(Some("Old Title"));
        entry.attachments = vec![track("https://youtu.be/abc")];
        let content = entry.content.clone();
        let s = ComposeScreen::from_entry(&entry, content);

        assert_eq!(
            s.track_input,
            "https://youtu.be/abc | Artist | Title | synthwave"
        );
        let edit = s.entry_edit().expect("an entry edit");
        assert!(
            edit.attachments.is_none(),
            "an untouched track must not be re-sent: § Edit Entry keeps what it is not told about"
        );
        assert!(edit.is_empty(), "nothing at all changed");
    }

    #[test]
    fn clearing_the_track_field_removes_the_attachment() {
        let mut entry = published_entry(Some("Old Title"));
        entry.attachments = vec![track("https://youtu.be/abc")];
        let content = entry.content.clone();
        let mut s = ComposeScreen::from_entry(&entry, content);

        s.track_input.clear();
        let edit = s.entry_edit().expect("an entry edit");
        assert_eq!(
            edit.attachments,
            Some(Vec::new()),
            "§ Edit Entry: an empty list is how attachments are removed"
        );
    }

    #[test]
    fn changing_the_track_replaces_the_attachment() {
        let mut entry = published_entry(Some("Old Title"));
        entry.attachments = vec![track("https://youtu.be/abc")];
        let content = entry.content.clone();
        let mut s = ComposeScreen::from_entry(&entry, content);

        s.track_input = "https://youtu.be/xyz | Artist | Title | synthwave".into();
        let edit = s.entry_edit().expect("an entry edit");
        assert_eq!(edit.attachments, Some(vec![track("https://youtu.be/xyz")]));
    }

    #[test]
    fn a_broken_track_line_is_not_read_as_a_removal() {
        // Half-typed input must not look like "the user cleared the track": the
        // submit is refused anyway, and a patch built from it would send `[]`.
        let mut entry = published_entry(Some("Old Title"));
        entry.attachments = vec![track("https://youtu.be/abc")];
        let content = entry.content.clone();
        let mut s = ComposeScreen::from_entry(&entry, content);

        s.track_input = "https://youtu.be/xyz | Artist".into();
        let edit = s.entry_edit().expect("an entry edit");
        assert!(edit.attachments.is_none());
    }

    #[test]
    fn metadata_the_one_line_form_cannot_express_makes_the_track_read_only() {
        // The pipe is a separator, so an artist of "AC|DC" re-splits into five
        // parts. Gating the field on the attachment's *variant* let that
        // through, and the unparseable line then refused the whole submit: the
        // title, the body and the flags were all locked out of an entry the
        // user had five minutes to fix.
        for (artist, title, genre) in [
            ("AC|DC", "Thunderstruck", "rock"),
            ("Artist", "Song | Reprise", "rock"),
            ("Artist", "Song", "Synthwave"),
        ] {
            let mut entry = published_entry(Some("Old Title"));
            entry.attachments = vec![Attachment::audio(
                "https://youtu.be/abc",
                artist,
                title,
                genre,
            )];
            let content = entry.content.clone();
            let mut s = ComposeScreen::from_entry(&entry, content);

            assert!(
                !s.kind.has_attachment(),
                "{artist}/{title}/{genre} does not round-trip, so the field must not be offered"
            );
            assert!(s.kind.locked_attachment_note().is_some());

            // And the rest of the entry is still editable.
            s.title_input = "Fixed Title".into();
            assert_eq!(
                s.handle_key(key(KeyCode::Enter, KeyModifiers::empty())),
                ComposeIntent::Submit,
                "the title edit must go through"
            );
            let edit = s.entry_edit().expect("an entry edit");
            assert_eq!(edit.title, Some(TitleEdit::Set("Fixed Title".into())));
            assert!(
                edit.attachments.is_none(),
                "and the track it could not express is left exactly where it was"
            );
        }
    }

    #[test]
    fn an_untouched_track_field_is_never_a_change() {
        // The round-trip is lossy in the successful direction too: the parser
        // trims each part and fills in the `origin` the server may omit. Diffing
        // the parsed attachment against the stored one therefore called an
        // untouched field a change, sent `attachments`, rewrote the stored
        // values and stamped `editedAt` for everyone.
        let stored: Vec<Attachment> = serde_json::from_str(
            r#"[{"type":"audio","src":"https://youtu.be/abc","artist":"Bjork ","title":"Army of Me","genre":"trip hop"}]"#,
        )
        .expect("must decode");
        assert!(
            matches!(stored.first(), Some(Attachment::Audio { origin, .. }) if origin.is_empty()),
            "the fixture is an attachment with no origin and a trailing space"
        );

        let mut entry = published_entry(Some("Old Title"));
        entry.attachments = stored;
        let content = entry.content.clone();
        let s = ComposeScreen::from_entry(&entry, content);

        let edit = s.entry_edit().expect("an entry edit");
        assert!(edit.attachments.is_none());
        assert!(edit.is_empty(), "nothing changed, so nothing is sent");
    }

    #[test]
    fn a_reply_posts_the_track_that_was_typed_on_it() {
        // v0.8.10 § Create Reply newly allows this, and nothing covered the
        // path from the reply composer to the request body.
        let mut s = ComposeScreen::new(
            ComposeKind::Reply {
                post_id: "p1".into(),
                parent_reply_id: None,
            },
            "this one".into(),
        );
        s.track_input = "https://youtu.be/abc | Artist | Title | ambient".into();
        assert_eq!(
            s.attachments_to_send(),
            vec![Attachment::audio(
                "https://youtu.be/abc",
                "Artist",
                "Title",
                "ambient"
            )]
        );
    }

    #[test]
    fn the_slug_field_states_the_limit_the_server_actually_enforces() {
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "hi".into());
        s.slug_input = "a".repeat(61);
        assert_eq!(
            s.handle_key(key(KeyCode::Enter, KeyModifiers::empty())),
            ComposeIntent::None
        );
        assert!(
            s.error.as_deref().is_some_and(|m| m.contains("60")),
            "{:?}",
            s.error
        );

        s.slug_input = "a".repeat(60);
        s.error = None;
        assert_eq!(
            s.handle_key(key(KeyCode::Enter, KeyModifiers::empty())),
            ComposeIntent::Submit
        );
    }

    #[test]
    fn an_entry_carrying_an_image_keeps_it_and_hides_the_field() {
        // v0.8.10 § Create Entry: sending an image back is a 400, and § Edit
        // Entry replaces the whole list — so the only safe patch is one with no
        // `attachments` at all, and the screen has to say why it is not asking.
        let mut entry = published_entry(Some("Old Title"));
        entry.attachments = vec![Attachment::Image {
            src: "https://bunker.cyberspace.online/x.png".into(),
            width: 8,
            height: 8,
        }];
        let content = entry.content.clone();
        let mut s = ComposeScreen::from_entry(&entry, content);

        assert!(!s.kind.has_attachment());
        assert!(s.kind.locked_attachment_note().is_some());
        assert!(
            !s.kind.focus_order().contains(&ConfirmField::Track),
            "a field that cannot be sent must not be focusable"
        );

        // Even with something in the buffer, the patch leaves attachments alone.
        s.track_input = "https://youtu.be/abc | Artist | Title | synthwave".into();
        let edit = s.entry_edit().expect("an entry edit");
        assert!(edit.attachments.is_none());
    }

    /// An edit screen over `published_entry`, with the body unchanged.
    fn entry_edit_screen(title: Option<&str>) -> ComposeScreen {
        let entry = published_entry(title);
        let content = entry.content.clone();
        ComposeScreen::from_entry(&entry, content)
    }

    #[test]
    fn from_entry_round_trips_every_editable_field() {
        let s = entry_edit_screen(Some("Old Title"));
        assert_eq!(s.title_input, "Old Title");
        assert_eq!(s.topics_input, "music, linux");
        assert!(s.is_public);
        assert!(s.is_nsfw);
        assert_eq!(s.slug_input, "original-slug");
        assert_eq!(s.focused, ConfirmField::Title);
        assert_eq!(s.kind.title(), " cs-tui • edit post p1 ");
    }

    #[test]
    fn plain_new_also_prefills_an_edit_kind() {
        // The prefill lives in the constructor every path goes through, so an
        // edit screen built the ordinary way cannot silently wipe a title or
        // flip a public entry private.
        let entry = published_entry(Some("Old Title"));
        let s = ComposeScreen::new(ComposeKind::edit_entry(&entry), "rewritten body".into());
        assert_eq!(s.title_input, "Old Title");
        assert!(s.is_public);
        let edit = s.entry_edit().unwrap();
        assert_eq!(edit.content.as_deref(), Some("rewritten body"));
        assert!(edit.title.is_none(), "an untouched title is left alone");
        assert!(edit.is_public.is_none(), "an untouched flag is left alone");
    }

    #[test]
    fn entry_edit_sends_only_what_changed() {
        let mut s = entry_edit_screen(Some("Old Title"));
        s.content = "corrected body".into();
        let edit = s.entry_edit().unwrap();
        assert_eq!(edit.content.as_deref(), Some("corrected body"));
        assert!(edit.title.is_none());
        assert!(edit.topics.is_none());
        assert!(edit.is_public.is_none());
        assert!(edit.is_nsfw.is_none());
        assert_eq!(
            serde_json::to_string(&edit).unwrap(),
            r#"{"content":"corrected body"}"#
        );
    }

    #[test]
    fn clearing_a_title_removes_it_rather_than_omitting_it() {
        let mut s = entry_edit_screen(Some("Old Title"));
        s.title_input.clear();
        let edit = s.entry_edit().unwrap();
        assert_eq!(edit.title, Some(TitleEdit::Remove));
        // The removal is the empty string, which is what the server reads.
        assert_eq!(serde_json::to_string(&edit).unwrap(), r#"{"title":""}"#);
    }

    #[test]
    fn an_absent_title_left_blank_is_omitted_not_removed() {
        let mut s = entry_edit_screen(None);
        s.content = "corrected body".into();
        let edit = s.entry_edit().unwrap();
        assert!(edit.title.is_none());
        let v: serde_json::Value = serde_json::to_value(&edit).unwrap();
        assert!(!v.as_object().unwrap().contains_key("title"));
    }

    #[test]
    fn retyping_the_same_title_sends_nothing() {
        let mut s = entry_edit_screen(Some("Old Title"));
        s.title_input = "  Old Title  ".into();
        s.content = "corrected body".into();
        assert!(s.entry_edit().unwrap().title.is_none());
    }

    #[test]
    fn entry_edit_carries_new_topics_and_flipped_flags() {
        let mut s = entry_edit_screen(Some("Old Title"));
        s.topics_input = "music".into();
        s.is_public = false;
        s.is_nsfw = false;
        let edit = s.entry_edit().unwrap();
        assert_eq!(edit.topics, Some(vec!["music".to_string()]));
        assert_eq!(edit.is_public, Some(false));
        assert_eq!(edit.is_nsfw, Some(false));
        assert!(edit.content.is_none(), "the body was never re-edited");
    }

    #[test]
    fn entry_edit_never_sends_the_frozen_slug() {
        // The slug is fixed once published and sending one is a 400, so neither
        // the patch nor the create path can carry it.
        let mut s = entry_edit_screen(Some("Old Title"));
        s.content = "corrected body".into();
        assert!(s.slug_to_send().is_none());
        let v: serde_json::Value = serde_json::to_value(s.entry_edit().unwrap()).unwrap();
        assert!(!v.as_object().unwrap().contains_key("slug"));
    }

    #[test]
    fn entry_edit_leaves_attachments_alone() {
        // This screen has no attachment editor, and an omitted list keeps what
        // the entry already carries, where an empty list would clear it.
        let mut s = entry_edit_screen(Some("Old Title"));
        s.content = "corrected body".into();
        assert!(s.entry_edit().unwrap().attachments.is_none());
    }

    #[test]
    fn entry_edit_is_none_for_every_other_kind() {
        for kind in [
            ComposeKind::NewEntry,
            ComposeKind::NewNote,
            ComposeKind::EditReply {
                reply_id: "r1".into(),
                original_content: "x".into(),
            },
        ] {
            assert!(ComposeScreen::new(kind, "body".into())
                .entry_edit()
                .is_none());
        }
    }

    #[test]
    fn an_unchanged_entry_edit_is_refused_before_it_is_sent() {
        let mut s = entry_edit_screen(Some("Old Title"));
        let intent = s.handle_key(key(KeyCode::Enter, KeyModifiers::empty()));
        assert_eq!(intent, ComposeIntent::None);
        assert!(s.error.as_deref().unwrap().contains("nothing changed"));
        assert!(!s.submitting);
    }

    #[test]
    fn a_changed_entry_edit_submits() {
        let mut s = entry_edit_screen(Some("Old Title"));
        s.content = "corrected body".into();
        assert_eq!(
            s.handle_key(key(KeyCode::Enter, KeyModifiers::empty())),
            ComposeIntent::Submit
        );
        assert!(s.submitting);
    }

    #[test]
    fn reply_edit_submits_only_when_the_content_moved() {
        let reply = published_reply();
        let mut same = ComposeScreen::from_reply(&reply, reply.content.clone());
        assert_eq!(
            same.handle_key(key(KeyCode::Enter, KeyModifiers::empty())),
            ComposeIntent::None
        );
        assert!(same.error.as_deref().unwrap().contains("nothing changed"));

        let mut changed = ComposeScreen::from_reply(&reply, "corrected reply".into());
        assert_eq!(
            changed.handle_key(key(KeyCode::Enter, KeyModifiers::empty())),
            ComposeIntent::Submit
        );
        assert!(changed.entry_edit().is_none(), "a reply edit sends content");
    }

    #[test]
    fn a_blank_edit_body_points_at_delete_instead() {
        let mut s = entry_edit_screen(Some("Old Title"));
        s.content = "   ".into();
        assert_eq!(
            s.handle_key(key(KeyCode::Enter, KeyModifiers::empty())),
            ComposeIntent::None
        );
        let msg = s.error.as_deref().unwrap();
        assert!(msg.contains("empty"));
        assert!(msg.contains("delete"));
        assert!(!s.submitting);
    }

    #[test]
    fn an_overlong_edited_title_is_rejected() {
        let mut s = entry_edit_screen(Some("Old Title"));
        s.title_input = "x".repeat(101);
        assert_eq!(
            s.handle_key(key(KeyCode::Enter, KeyModifiers::empty())),
            ComposeIntent::None
        );
        assert!(s.error.is_some());
        assert!(!s.submitting);
    }

    #[test]
    fn tab_cycles_an_entry_edit_and_skips_the_frozen_slug() {
        let mut s = entry_edit_screen(Some("Old Title"));
        assert_eq!(s.focused, ConfirmField::Title);
        s.handle_key(key(KeyCode::Tab, KeyModifiers::empty()));
        assert_eq!(s.focused, ConfirmField::Topics);
        s.handle_key(key(KeyCode::Tab, KeyModifiers::empty()));
        assert_eq!(s.focused, ConfirmField::Track);
        s.handle_key(key(KeyCode::Tab, KeyModifiers::empty()));
        assert_eq!(s.focused, ConfirmField::Warning);
        s.handle_key(key(KeyCode::Tab, KeyModifiers::empty()));
        assert_eq!(s.focused, ConfirmField::EventTitle);
        s.handle_key(key(KeyCode::Tab, KeyModifiers::empty()));
        assert_eq!(s.focused, ConfirmField::Public);
        s.handle_key(key(KeyCode::Tab, KeyModifiers::empty()));
        assert_eq!(
            s.focused,
            ConfirmField::Nsfw,
            "replies stay as published: no toggle"
        );
        s.handle_key(key(KeyCode::Tab, KeyModifiers::empty()));
        assert_eq!(s.focused, ConfirmField::Title);
    }

    #[test]
    fn a_new_entry_sends_a_trimmed_content_warning_only_when_set() {
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "hi".into());
        assert_eq!(s.content_warning_to_send(), None);
        s.focused = ConfirmField::Warning;
        for c in "  spiders ".chars() {
            s.handle_key(key(KeyCode::Char(c), KeyModifiers::empty()));
        }
        assert_eq!(s.warning_input, "  spiders ");
        assert_eq!(s.content_warning_to_send().as_deref(), Some("spiders"));
    }

    #[test]
    fn space_types_into_the_content_warning_rather_than_toggling() {
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "hi".into());
        s.focused = ConfirmField::Warning;
        s.handle_key(key(KeyCode::Char('a'), KeyModifiers::empty()));
        s.handle_key(key(KeyCode::Char(' '), KeyModifiers::empty()));
        s.handle_key(key(KeyCode::Char('b'), KeyModifiers::empty()));
        assert_eq!(s.warning_input, "a b");
        assert!(!s.is_public && !s.is_nsfw);
    }

    #[test]
    fn an_overlong_content_warning_is_refused_before_it_leaves() {
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "hi".into());
        s.warning_input = "w".repeat(MAX_CONTENT_WARNING_LEN + 1);
        assert_eq!(
            s.handle_key(key(KeyCode::Enter, KeyModifiers::empty())),
            ComposeIntent::None
        );
        assert!(s.error.as_deref().unwrap().contains("content warning"));
        assert!(!s.submitting);

        s.warning_input = "w".repeat(MAX_CONTENT_WARNING_LEN);
        assert_eq!(
            s.handle_key(key(KeyCode::Enter, KeyModifiers::empty())),
            ComposeIntent::Submit
        );
    }

    #[test]
    fn only_entries_carry_a_content_warning() {
        for kind in [
            ComposeKind::Reply {
                post_id: "p".into(),
                parent_reply_id: None,
            },
            ComposeKind::NewNote,
            ComposeKind::GuildThread {
                guild_slug: "g".into(),
            },
        ] {
            assert!(
                !kind.focus_order().contains(&ConfirmField::Warning),
                "{kind:?}"
            );
            let mut s = ComposeScreen::new(kind, "hi".into());
            s.warning_input = "spiders".into();
            assert_eq!(s.content_warning_to_send(), None);
        }
    }

    fn entry_with_warning(cw: Option<&str>) -> ComposeScreen {
        let mut entry = published_entry(Some("Old Title"));
        entry.content_warning = cw.map(str::to_string);
        let content = entry.content.clone();
        ComposeScreen::from_entry(&entry, content)
    }

    #[test]
    fn an_edit_prefills_the_warning_and_leaves_it_alone_when_untouched() {
        let mut s = entry_with_warning(Some("spiders"));
        assert_eq!(s.warning_input, "spiders");
        s.title_input = "New Title".into();
        let edit = s.entry_edit().unwrap();
        assert!(edit.content_warning.is_none(), "untouched is not sent");
    }

    #[test]
    fn clearing_a_warning_on_an_edit_sends_the_removal() {
        let mut s = entry_with_warning(Some("spiders"));
        s.warning_input = "   ".into();
        let edit = s.entry_edit().unwrap();
        assert_eq!(edit.content_warning.as_deref(), Some(""));
        assert_eq!(
            s.handle_key(key(KeyCode::Enter, KeyModifiers::empty())),
            ComposeIntent::Submit,
            "a removal alone is a change worth sending"
        );
    }

    #[test]
    fn adding_or_changing_a_warning_on_an_edit_sends_it_trimmed() {
        let mut s = entry_with_warning(None);
        s.warning_input = " eye strain ".into();
        assert_eq!(
            s.entry_edit().unwrap().content_warning.as_deref(),
            Some("eye strain")
        );

        let mut s = entry_with_warning(Some("spiders"));
        s.warning_input = "spiders, lots".into();
        assert_eq!(
            s.entry_edit().unwrap().content_warning.as_deref(),
            Some("spiders, lots")
        );
    }

    #[test]
    fn an_edit_with_no_warning_and_a_blank_field_sends_nothing() {
        let s = entry_with_warning(None);
        assert!(s.entry_edit().unwrap().content_warning.is_none());
    }

    #[test]
    fn a_reply_edit_has_no_focusable_fields() {
        let mut s = ComposeScreen::from_reply(&published_reply(), "corrected".into());
        s.handle_key(key(KeyCode::Tab, KeyModifiers::empty()));
        assert_eq!(s.focused, ConfirmField::Topics);
        // Typing still cannot reach the topics box: replies have no topics.
        assert!(!s.kind.has_topics());
    }

    #[test]
    fn ctrl_e_re_edits_an_edit_body_too() {
        let mut s = entry_edit_screen(Some("Old Title"));
        assert_eq!(
            s.handle_key(key(KeyCode::Char('e'), KeyModifiers::CONTROL)),
            ComposeIntent::Edit
        );
    }

    fn render_to_string(s: &ComposeScreen) -> String {
        let theme = Theme::cyber();
        let backend = ratatui::backend::TestBackend::new(80, 20);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|f| s.render(f, f.area(), &theme)).unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect()
    }

    #[test]
    fn an_edit_shows_its_slug_read_only_and_explains_the_title_field() {
        let out = render_to_string(&entry_edit_screen(Some("Old Title")));
        assert!(out.contains("original-slug"), "the frozen slug is visible");
        assert!(out.contains("fixed once published"), "and says why: {out}");
        assert!(out.contains("clearing it removes the title"));
        assert!(out.contains("Old Title"), "the title prefill is visible");
        assert!(out.contains("music, linux"), "the topic prefill is visible");
        assert!(out.contains("[x] public"), "the flags round-trip");
        assert!(out.contains("[x] NSFW"));
        assert!(out.contains("content warning (optional"));
    }

    #[test]
    fn an_edit_of_a_warned_entry_explains_clearing_the_warning() {
        let out = render_to_string(&entry_with_warning(Some("spiders")));
        assert!(out.contains("spiders"), "the warning prefill is visible");
        assert!(out.contains("clearing it removes the warning"), "{out}");
    }

    #[test]
    fn a_new_entry_still_offers_an_editable_slug() {
        let out = render_to_string(&ComposeScreen::new(ComposeKind::NewEntry, "hi".into()));
        assert!(out.contains("blank = auto"));
        assert!(!out.contains("fixed once published"));
    }

    #[test]
    fn an_entry_left_as_it_was_is_not_an_edit() {
        let mut entry = published_entry(None);
        entry.content = "one\r\ntwo".into();
        entry.title = Some("Title ".into());
        for content in ["one\r\ntwo", "one\ntwo", "one\ntwo\n"] {
            let s = ComposeScreen::from_entry(&entry, content.into());
            let edit = s.entry_edit().expect("an entry edit");
            assert!(edit.is_empty(), "{content:?}: {edit:?}");
        }
        let s = ComposeScreen::from_entry(&entry, "one\ntwo\nthree".into());
        assert!(s.entry_edit().expect("an entry edit").content.is_some());
    }

    #[test]
    fn a_title_or_topics_the_reader_left_alone_never_block_the_edit() {
        let ctrl_d = key(KeyCode::Char('d'), KeyModifiers::CONTROL);
        let mut entry = published_entry(None);
        entry.title = Some("t".repeat(400));
        let mut s = ComposeScreen::from_entry(&entry, "a new body".into());
        assert_eq!(s.handle_key(ctrl_d), ComposeIntent::Submit, "{:?}", s.error);

        let topics: Vec<String> = ["Rust", "a", "b", "c"].map(String::from).to_vec();
        let note = || ComposeKind::UpdateNote {
            note_id: "n".into(),
            topics: topics.clone(),
        };
        let mut s = ComposeScreen::new(note(), "a new body".into());
        s.topics_input = topics.join(", ");
        assert_eq!(s.handle_key(ctrl_d), ComposeIntent::Submit, "{:?}", s.error);
        // Changed, they are checked like any other.
        let mut s = ComposeScreen::new(note(), "a new body".into());
        s.topics_input = "Rust, a, b, c, d".into();
        assert_eq!(s.handle_key(ctrl_d), ComposeIntent::None);
        assert!(s.error.is_some());
    }

    #[test]
    fn a_ctrl_chord_types_nothing_into_a_field() {
        let mut s = ComposeScreen::new(ComposeKind::NewEntry, "x".into());
        s.handle_key(key(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(s.title_input, "");
        let altgr = KeyModifiers::CONTROL | KeyModifiers::ALT;
        s.handle_key(key(KeyCode::Char('@'), altgr));
        assert_eq!(s.title_input, "@");
    }
}
