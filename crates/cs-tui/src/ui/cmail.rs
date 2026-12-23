//! C-Mail screen — private 1:1 conversations.
//!
//! Message bodies are drawn by the shared [`super::chat`] primitives, so a
//! C-Mail message renders exactly as its cIRC twin does: wrapped text, decoded
//! art, a text style, the third-person action form and one compact chip per
//! attachment (§ Message fields). You can delete your own messages (`d`, v0.9.8
//! § Delete a Message), which leaves the same tombstone cIRC does; C-Mail has
//! no flag endpoint, so there is no moderation key.
//!
//! The inline composer is the shared [`super::composer`] strip, so a long draft
//! soft-wraps and scrolls here exactly as it does in a cIRC room. It has no
//! caret keys, though: Home/End and the arrows scroll the thread while the
//! composer stays focused, so the caret lives at the end of the draft.
//!
//! The screen also carries both halves of the typing indicator (§ Typing
//! Indicator): the inbound one is re-derived from the presence entries on every
//! render, since a flag going stale produces no event, and the outbound one is
//! reported to the shell as [`CmailIntent::TypingActive`] /
//! [`CmailIntent::TypingIdle`] so the shell can throttle the network calls.
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use cs_api::{
    CmailConversation, CmailMessage, CmailMessageUpdate, CmailPresence, CmailPresenceUpdate,
    CmailTypingResponse, CmailTypingStatus, CmailUser,
};
use ratatui::layout::{Constraint, Direction, Layout, Rect, Size};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, ListItem, Paragraph};
use ratatui::Frame;

use ratatui_image::picker::Picker;
use ratatui_image::protocol::Protocol;
use ratatui_image::{Image, Resize};

use super::chat;
use super::composer;
use super::list::{self, TabState};
use super::theme::Theme;

/// Turn a message into what § Delete a Message leaves of it.
fn tombstone(m: &mut CmailMessage) {
    cs_api::CmailMessagePatch {
        content: Some("[DELETED]".to_string()),
        deleted: Some(true),
    }
    .apply_to(m);
}

/// Whether `other` sent `m`: by id when both carry one, else by handle.
fn sent_by(m: &CmailMessage, other: &cs_api::CmailUser) -> bool {
    if !other.user_id.is_empty() && !m.sender_id.is_empty() {
        return m.sender_id == other.user_id;
    }
    m.sender_username
        .trim()
        .eq_ignore_ascii_case(other.username.trim())
}

/// A line of a server reply shown in the thread (`/help`): the same local
/// notice cIRC draws. Nobody sent it, so it has no id and no sender, which is
/// what keeps `d` and the unread divider off it.
fn local_notice(line: &str, continued: bool, timestamp: i64) -> CmailMessage {
    CmailMessage {
        content: line.to_string(),
        timestamp,
        sender_id: if continued { NOTICE_CONTINUED } else { "" }.to_string(),
        ..CmailMessage::default()
    }
}

/// The `sender_id` of a notice line that carries on the one above it.
const NOTICE_CONTINUED: &str = "*";

fn is_local_notice(m: &CmailMessage) -> bool {
    m.id.is_empty()
        && m.sender_username.is_empty()
        && matches!(m.sender_id.as_str(), "" | NOTICE_CONTINUED)
}

/// Maximum optimistic-outgoing lines shown before collapsing to a "+N more".
const MAX_OUTGOING_ROWS: usize = 4;

/// Collapse a (possibly multi-line) string onto one line: every run of
/// whitespace, line breaks included, becomes a single space.
///
/// For text drawn into a one-row slot. ratatui drops a newline from a span
/// rather than breaking on it, so a multi-line message drawn as-is would run
/// the last word of each line straight into the first word of the next. A
/// message can hold line breaks since v0.9.1 (§ Send a Message).
pub(crate) fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Collapse a (possibly multi-line) string to a single truncated line for a
/// compact preview.
pub(crate) fn one_line_preview(s: &str, max: usize) -> String {
    super::text::truncate_to_width(&one_line(s), max)
}

/// The display name to show for a C-Mail user: their profile display name when
/// set, otherwise the username.
fn display_name_of(user: &CmailUser) -> &str {
    match &user.display_name {
        Some(name) if !name.trim().is_empty() => name,
        _ => &user.username,
    }
}

/// A stable per-user colour for the avatar initial, hashed from the username so
/// the same person always gets the same colour. Uses the 16-colour ANSI palette
/// so it adapts to the terminal theme.
pub(crate) fn avatar_color(username: &str) -> Color {
    const PALETTE: [Color; 6] = [
        Color::Cyan,
        Color::Green,
        Color::Yellow,
        Color::Magenta,
        Color::Blue,
        Color::Red,
    ];
    let hash = username.bytes().fold(0u32, |acc, b| {
        acc.wrapping_mul(31).wrapping_add(u32::from(b))
    });
    PALETTE[hash as usize % PALETTE.len()]
}

/// A one-character coloured avatar for a user (the first alphanumeric of their
/// display name), a cheap visual anchor that works in any terminal.
fn avatar_span(user: &CmailUser) -> Span<'static> {
    let label = display_name_of(user);
    let initial = label
        .chars()
        .find(|c| c.is_alphanumeric())
        .unwrap_or('?')
        .to_uppercase()
        .next()
        .unwrap_or('?');
    Span::styled(
        format!("{initial} "),
        Style::default()
            .fg(avatar_color(&user.username))
            .add_modifier(Modifier::BOLD),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CmailIntent {
    /// Say something to the reader without touching the conversation.
    ///
    /// C-Mail has no local-notice mechanism the way cIRC does, so a refusal
    /// surfaces as a toast rather than as a line in the transcript.
    Warn(String),
    RefreshConversations,
    OpenConversation {
        conversation_id: String,
    },
    LoadOlder {
        conversation_id: String,
        before: Option<i64>,
    },
    StartNew,
    SubmitNew {
        username: String,
    },
    CancelInput,
    BackToConversations,
    StartCompose {
        conversation_id: String,
        draft: String,
    },
    SendMessage {
        conversation_id: String,
        content: String,
    },
    RetryFailed {
        conversation_id: String,
        contents: Vec<String>,
    },
    /// The user typed into the inline composer and it now holds an unsent
    /// draft: publish the typing flag (§ Typing Indicator).
    ///
    /// Emitted on every keystroke, deliberately: the screen has no clock, so
    /// the shell owns the throttle and the heartbeat.
    TypingActive {
        conversation_id: String,
    },
    /// The inline composer went idle (the draft was emptied) or lost focus:
    /// clear the typing flag rather than waiting for it to age out.
    TypingIdle {
        conversation_id: String,
    },
    /// Open the selected message's picture in the user's browser (`o`).
    OpenUrl(String),
    /// Play the selected message's jukebox track (`o`), which outranks a
    /// picture on a message carrying both.
    PlayJukebox(super::audio::JukeboxTrack),
    /// Delete one of the reader's own messages (`d`, v0.9.8 § Delete a
    /// Message). It cannot be undone, so it goes through the `y` confirmation
    /// unless `confirm_deletes` is off.
    DeleteMessage {
        conversation_id: String,
        message_id: String,
    },
    Quit,
    None,
}

// One `CmailMode` exists at a time (the screen's current view), so the size gap
// between the open-conversation variant and the small ones isn't worth boxing
// (which would only add derefs on the hot render path).
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum CmailMode {
    Conversations,
    Starting {
        username: String,
    },
    Conversation {
        conversation: CmailConversation,
        messages: TabState<CmailMessage>,
    },
}

/// An optimistically-shown outgoing message: rendered immediately when you send
/// from the inline composer, before the server echo lands. Cleared on success;
/// marked `failed` if the send errors.
#[derive(Debug, Clone)]
pub struct Outgoing {
    pub content: String,
    pub failed: bool,
}

/// The inbound typing indicator for the open conversation: whatever the
/// `dm_presence/<conversationId>` RTDB node currently holds, plus the staleness
/// window the server asked for (§ Typing Indicator).
///
/// Both participants appear on that node (this client publishes its own flag
/// there too), so the reader is picked out at render time rather than on
/// arrival, and the flag is re-evaluated against the clock every frame because
/// one going stale produces no event to react to.
#[derive(Debug)]
struct TypingState {
    /// One entry per participant, keyed by user id. Two at most in a 1:1
    /// conversation, so a `Vec` beats a map.
    entries: Vec<CmailPresence>,
    /// How long a flag survives without a refresh.
    stale_after: Duration,
}

impl Default for TypingState {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            // The server states the window on every typing call, so this only
            // stands in until one has answered. Taken from cs-api's own
            // fallback rather than written out here, so the figure lives in one
            // place.
            stale_after: CmailTypingResponse::default().stale_after(),
        }
    }
}

impl TypingState {
    /// Merge one decoded RTDB update into the held entries.
    fn apply(&mut self, update: CmailPresenceUpdate) {
        match update {
            CmailPresenceUpdate::Full(entry) => self.upsert(entry),
            CmailPresenceUpdate::Partial { user_id, patch } => {
                // A fragment is not an entry, so one for nobody held is dropped,
                // unless it names the person: then it is their entry arriving
                // as a patch, and dropping it would keep "is typing" down for a
                // whole conversation (typing has no poll to fall back on).
                if let Some(entry) = self.entries.iter_mut().find(|e| e.user_id == user_id) {
                    patch.apply_to(entry);
                } else if patch
                    .username
                    .as_deref()
                    .is_some_and(|u| !u.trim().is_empty())
                {
                    let mut entry = CmailPresence {
                        user_id,
                        ..CmailPresence::default()
                    };
                    patch.apply_to(&mut entry);
                    self.entries.push(entry);
                }
            }
            CmailPresenceUpdate::Removed { user_id } => {
                self.entries.retain(|e| e.user_id != user_id);
            }
        }
    }

    /// Replace the entry held for this user id, or add it.
    fn upsert(&mut self, entry: CmailPresence) {
        match self.entries.iter_mut().find(|e| e.user_id == entry.user_id) {
            Some(held) => *held = entry,
            None => self.entries.push(entry),
        }
    }
}

pub struct CmailScreen {
    pub conversations: TabState<CmailConversation>,
    pub mode: CmailMode,
    /// Inline composer buffer for the open conversation.
    draft: String,
    /// Whether the inline composer is focused (capturing text) vs. browse mode.
    composing: bool,
    /// Optimistic outgoing messages awaiting their server echo.
    outgoing: Vec<Outgoing>,
    /// Active `/` filter over the conversation list (`Some` while the box is open).
    conv_filter: Option<String>,
    /// Ids of the messages whose spoiler the reader has revealed with `v`.
    /// Reader state, not message state, so it lives here and not on the wire.
    revealed: HashSet<String>,
    /// The other participant's live typing state.
    typing: TypingState,
    /// The message `d` armed for deletion, waiting for `y`.
    confirming_delete: Option<String>,
    /// The conversation being started, if the reader is still waiting for it.
    /// Opening another, or pressing Esc, stops the wait.
    pub awaiting_start: Option<u64>,
    /// Raw bytes of images already fetched, keyed by URL. Same model as cIRC:
    /// decoding is lazy, at render time, once the target cell size is known.
    image_bytes: RefCell<HashMap<String, Vec<u8>>>,
    /// URLs already asked for, so a failed fetch is not retried in a loop.
    image_requested: RefCell<HashSet<String>>,
    /// URLs whose fetch failed; they fall back to a chip instead of a band.
    image_failed: RefCell<HashSet<String>>,
    /// Encoded protocols with the size they were built for, so a resize
    /// rebuilds rather than drawing a stale picture.
    image_protocols: RefCell<HashMap<String, (Protocol, Size)>>,
}

impl std::fmt::Debug for CmailScreen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CmailScreen")
            .field("conversations", &self.conversations)
            .field("mode", &self.mode)
            .field("draft", &self.draft)
            .field("composing", &self.composing)
            .field("outgoing", &self.outgoing)
            .field("conv_filter", &self.conv_filter)
            .field("revealed", &self.revealed)
            .field("typing", &self.typing)
            .field("images_cached", &self.image_bytes.borrow().len())
            .finish_non_exhaustive()
    }
}

impl CmailScreen {
    /// The conversation currently open, if any.
    #[must_use]
    pub fn open_conversation_id(&self) -> Option<&str> {
        match &self.mode {
            CmailMode::Conversation { conversation, .. } => {
                Some(conversation.conversation_id.as_str())
            }
            _ => None,
        }
    }

    /// Record that `url` could not be fetched, so no band is held open for it.
    ///
    /// Without this the layout reserves rows for a picture that will never
    /// arrive *and* suppresses the `[image]` chip, because as far as the layout
    /// knows one is being drawn. The reader gets a blank hole with nothing to
    /// explain it. Marking the URL failed puts the chip back.
    pub fn note_image_failed(&self, url: &str) {
        self.image_failed.borrow_mut().insert(url.to_string());
    }

    /// The bytes already fetched for `url`, for the fullscreen modal.
    #[must_use]
    pub fn held_image_bytes(&self, url: &str) -> Option<Vec<u8>> {
        self.image_bytes.borrow().get(url).cloned()
    }

    /// Hand the screen the bytes of an image it asked for.
    pub fn cache_image_bytes(&self, url: String, bytes: Vec<u8>) {
        self.image_bytes.borrow_mut().insert(url, bytes);
    }

    /// Image URLs in the open conversation worth fetching now.
    ///
    /// Everything held, not only what is on screen, so scrolling back does not
    /// show a blank gap for the length of a round trip. Each URL is handed out
    /// once per session.
    pub fn image_urls_to_fetch(&self, conversation_id: &str, limit: usize) -> Vec<String> {
        let CmailMode::Conversation {
            conversation,
            messages,
        } = &self.mode
        else {
            return Vec::new();
        };
        if conversation.conversation_id != conversation_id {
            return Vec::new();
        }
        let mut requested = self.image_requested.borrow_mut();
        let bytes = self.image_bytes.borrow();
        messages
            .items
            .iter()
            .filter_map(|m| chat::inline_image_url(&m.extras))
            // Three steps, and the order of all three matters. Skip what is
            // already held or already asked for, *then* cap the batch, and only
            // then mark. Capping before the skip would re-take the same URLs
            // every call and hand back nothing; marking before the cap would
            // spend URLs that were never fetched, and a spent URL is never
            // offered again.
            .filter(|url| !bytes.contains_key(url) && !requested.contains(url))
            .take(limit)
            .collect::<Vec<_>>()
            .into_iter()
            .inspect(|url| {
                requested.insert(url.clone());
            })
            .collect()
    }

    pub fn new() -> Self {
        Self {
            conversations: TabState::loading(),
            mode: CmailMode::Conversations,
            draft: String::new(),
            composing: false,
            outgoing: Vec::new(),
            conv_filter: None,
            revealed: HashSet::new(),
            typing: TypingState::default(),
            confirming_delete: None,
            awaiting_start: None,
            image_bytes: RefCell::new(HashMap::new()),
            image_requested: RefCell::new(HashSet::new()),
            image_failed: RefCell::new(HashSet::new()),
            image_protocols: RefCell::new(HashMap::new()),
        }
    }

    /// Whether the `/` conversation-list filter box is open.
    pub fn is_filtering(&self) -> bool {
        self.conv_filter.is_some()
    }

    /// Indices into the conversation list matching the active `/` filter (by
    /// username or display name, case-insensitive). All indices when no filter.
    fn conversation_view(&self) -> Vec<usize> {
        let query = match &self.conv_filter {
            Some(q) if !q.is_empty() => Some(q.to_lowercase()),
            _ => None,
        };
        self.conversations
            .items
            .iter()
            .enumerate()
            .filter(|(_, c)| match &query {
                Some(q) => {
                    c.other_user.username.to_lowercase().contains(q)
                        || display_name_of(&c.other_user).to_lowercase().contains(q)
                }
                None => true,
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// Close the `/` filter box. Returns `true` if it was open.
    pub fn clear_conversation_filter(&mut self) -> bool {
        if self.conv_filter.take().is_some() {
            self.conversations.selected = 0;
            true
        } else {
            false
        }
    }

    /// Test helper: a screen already open on `conversation` with an empty thread.
    #[cfg(test)]
    pub fn for_open_conversation(conversation: CmailConversation) -> Self {
        let mut s = Self::new();
        s.conversations.loading = false;
        s.conversations.items.push(conversation.clone());
        s.mode = CmailMode::Conversation {
            conversation,
            messages: TabState::default(),
        };
        s
    }

    /// Test helper: the current inline-composer draft.
    #[cfg(test)]
    pub fn draft_for_test(&self) -> &str {
        &self.draft
    }

    /// Reset the transient conversation-view state (called when a conversation is
    /// opened, so a prior thread's draft/pending sends — and the list filter —
    /// don't leak into it).
    fn reset_composer(&mut self) {
        self.confirming_delete = None;
        self.draft.clear();
        self.composing = false;
        self.outgoing.clear();
        self.conv_filter = None;
        // Both are per-thread reader state: a spoiler revealed in one
        // conversation stays hidden in the next, and the other participant's
        // typing flag has nothing to say about the thread being opened.
        self.revealed.clear();
        self.typing = TypingState::default();
    }

    /// Whether `d` is waiting for its `y`.
    pub fn is_confirming_delete(&self) -> bool {
        self.confirming_delete.is_some()
    }

    pub fn is_text_input(&self) -> bool {
        // The filter box only exists in Conversations mode, so `is_filtering`
        // alone is sufficient there.
        matches!(self.mode, CmailMode::Starting { .. })
            || (self.composing && matches!(self.mode, CmailMode::Conversation { .. }))
            || self.is_filtering()
    }

    /// Prefill the inline composer with `content` and focus it — used when the
    /// full editor hands its text back for a final review + send.
    pub fn set_draft_and_focus(&mut self, content: String) {
        if matches!(self.mode, CmailMode::Conversation { .. }) {
            self.draft = content;
            self.composing = true;
        }
    }

    /// Whether the user is currently looking at the open conversation with
    /// `username` (used to suppress a "new mail" toast for a thread they're
    /// already reading).
    pub fn viewing_conversation_with(&self, username: &str) -> bool {
        match &self.mode {
            CmailMode::Conversation { conversation, .. } => {
                conversation.other_user.username == username
            }
            _ => false,
        }
    }

    /// The conversation whose typing flag should be kept alive, i.e. the open
    /// one when its inline composer is focused and holds an unsent draft
    /// (§ Typing Indicator).
    ///
    /// The shell drives the heartbeat off this rather than off the intents
    /// alone, because two paths change the draft without a keystroke reaching
    /// [`Self::handle_key`]: a bracketed paste ([`Self::paste_text`]) and the
    /// full editor handing its text back ([`Self::set_draft_and_focus`]).
    pub fn typing_conversation(&self) -> Option<&str> {
        match &self.mode {
            CmailMode::Conversation { conversation, .. }
                if self.composing && !self.draft.trim().is_empty() =>
            {
                Some(&conversation.conversation_id)
            }
            _ => None,
        }
    }

    /// Whether `conversation_id` is the conversation currently open.
    fn is_open_conversation(&self, conversation_id: &str) -> bool {
        matches!(
            &self.mode,
            CmailMode::Conversation { conversation, .. }
                if conversation.conversation_id == conversation_id
        )
    }

    /// Merge live typing-indicator changes into the open conversation, as
    /// decoded from the `dm_presence/<conversationId>` RTDB node by
    /// [`cs_api::cmail_presence_updates_from_rtdb_event`]
    /// (§ Reading in real time).
    ///
    /// Updates for any other conversation are dropped: only one is open at a
    /// time, and a late event from the previous one must not raise an indicator
    /// over this one.
    pub fn apply_typing_presence(
        &mut self,
        conversation_id: &str,
        updates: Vec<CmailPresenceUpdate>,
    ) {
        if !self.is_open_conversation(conversation_id) {
            return;
        }
        for update in updates {
            self.typing.apply(update);
        }
    }

    /// Record the staleness window the server asked for (§ Typing Indicator),
    /// read off the response to `POST /v1/cmail/:conversationId/typing`.
    ///
    /// The spec is explicit that the figure comes off the response rather than
    /// being assumed, and it is the window this screen ages inbound flags out
    /// with, so the outbound call is what teaches it.
    pub fn set_typing_stale_after(&mut self, conversation_id: &str, stale_after: Duration) {
        if !self.is_open_conversation(conversation_id) {
            return;
        }
        self.typing.stale_after = stale_after;
    }

    /// Apply a polled `GET /v1/cmail/:conversationId/typing` answer
    /// (§ Typing Indicator).
    ///
    /// The status is the answer as of the moment of the call, so the entry is
    /// stamped with the time it arrived rather than with `since` (which is when
    /// they started composing, not when the flag was last refreshed). It then
    /// ages out from there like any other entry, so a poll that is never
    /// followed up cannot leave the indicator stuck on.
    pub fn apply_typing_status(&mut self, conversation_id: &str, status: &CmailTypingStatus) {
        let CmailMode::Conversation { conversation, .. } = &self.mode else {
            return;
        };
        if conversation.conversation_id != conversation_id {
            return;
        }
        let other = &conversation.other_user;
        self.typing.stale_after = status.stale_after();
        if status.typing && !(status.user_id.is_empty() && status.username.is_empty()) {
            self.typing.upsert(CmailPresence {
                user_id: status.user_id.clone(),
                username: status.username.clone(),
                typing: true,
                timestamp: now_epoch_millis(),
            });
        } else {
            // Nobody is typing, so drop what is held for them instead of
            // waiting for it to age out.
            self.typing
                .entries
                .retain(|e| !presence_from_other(e, other));
        }
    }

    /// Append a reply the server sent in place of posting (`/help`) to the open
    /// conversation, a row per line so a long one scrolls. The next reload,
    /// after a send, clears it.
    pub fn append_notice(&mut self, conversation_id: &str, text: &str) {
        if self.open_conversation_id() != Some(conversation_id) {
            return;
        }
        let CmailMode::Conversation { messages, .. } = &mut self.mode else {
            return;
        };
        let was_at_bottom = messages.selected + 1 >= messages.items.len();
        let now = now_epoch_millis();
        for (i, line) in text.trim().lines().enumerate() {
            messages.items.push(local_notice(line, i > 0, now));
        }
        messages.loaded = true;
        if was_at_bottom {
            messages.selected = messages.items.len().saturating_sub(1);
        }
    }

    /// Resolve a command the server answered without posting: drop its
    /// optimistic row and nothing else, since there is nothing to reload.
    pub fn finish_command(&mut self, conversation_id: &str, content: &str) {
        if self.open_conversation_id() == Some(conversation_id) {
            self.clear_outgoing(content);
        }
    }

    /// Drop the optimistic row for a send that went through.
    fn clear_outgoing(&mut self, content: &str) {
        if let Some(pos) = self
            .outgoing
            .iter()
            .position(|o| !o.failed && o.content == content)
        {
            self.outgoing.remove(pos);
        }
    }

    /// Whether `m` is one the reader sent: anything not from the other
    /// participant, since a conversation has two. Matched on the user id, or
    /// on the handle when either side lacks one.
    fn is_from_me(&self, m: &CmailMessage) -> bool {
        let CmailMode::Conversation { conversation, .. } = &self.mode else {
            return false;
        };
        !sent_by(m, &conversation.other_user)
    }

    /// The selected message's id when `d` may delete it: the reader's own, not
    /// already deleted (deleting twice is a `409`).
    fn selected_deletable_id(&self) -> Option<String> {
        let m = self.selected_message()?;
        (self.is_from_me(m) && !m.extras.deleted && !m.id.is_empty()).then(|| m.id.clone())
    }

    /// Turn a message into the tombstone § Delete a Message describes: the
    /// content `[DELETED]`, every extra stripped, the name and time kept.
    /// Answers whether the message was found.
    pub fn mark_deleted(&mut self, conversation_id: &str, message_id: &str) -> bool {
        let CmailMode::Conversation {
            conversation,
            messages,
        } = &mut self.mode
        else {
            return false;
        };
        if conversation.conversation_id != conversation_id {
            return false;
        }
        let Some(m) = messages.items.iter_mut().find(|m| m.id == message_id) else {
            return false;
        };
        tombstone(m);
        self.revealed.remove(message_id);
        true
    }

    /// The message the reader has selected in the open conversation.
    fn selected_message(&self) -> Option<&CmailMessage> {
        match &self.mode {
            CmailMode::Conversation { messages, .. } => messages.items.get(messages.selected),
            _ => None,
        }
    }

    /// The "…is typing" line for the open conversation as of `now_ms`, or
    /// `None` when the other participant is not typing.
    ///
    /// Re-derived every render rather than latched, because § Typing Indicator
    /// makes the flag expire on a clock: it counts only while `typing` is set
    /// *and* the entry is newer than the staleness window, and a flag going
    /// stale produces no event, so a latched indicator would never come down.
    fn typing_label(&self, now_ms: i64) -> Option<String> {
        let CmailMode::Conversation { conversation, .. } = &self.mode else {
            return None;
        };
        let other = &conversation.other_user;
        let stale_after = self.typing.stale_after;
        self.typing
            .entries
            .iter()
            .find(|e| presence_from_other(e, other) && e.is_typing_at(now_ms, stale_after))
            .map(|_| format!("{} is typing…", display_name_of(other)))
    }

    pub fn paste_text(&mut self, text: &str) {
        if let CmailMode::Starting { username } = &mut self.mode {
            username.push_str(&super::input::collapse_newlines(text));
        } else if let Some(q) = self.conv_filter.as_mut() {
            q.push_str(&super::input::collapse_newlines(text));
            self.conversations.selected = 0;
        } else if self.composing && matches!(self.mode, CmailMode::Conversation { .. }) {
            // A pasted message body keeps its line breaks: since v0.9.1 they are
            // part of the message, and the composer shows them as rows. As
            // `\n`, whatever the terminal pasted them as.
            self.draft
                .push_str(&super::input::normalize_line_breaks(text));
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> CmailIntent {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return CmailIntent::Quit;
        }
        if key.code == KeyCode::Esc {
            if let Some(intent) = self.handle_escape() {
                return intent;
            }
        }

        match &mut self.mode {
            CmailMode::Conversations => self.handle_conversations_key(key),
            CmailMode::Starting { username } => handle_starting_key(key, username),
            CmailMode::Conversation { .. } => self.handle_conversation_key(key),
        }
    }

    pub fn handle_escape(&mut self) -> Option<CmailIntent> {
        // Esc never confirms anything, and a delete armed here must not be
        // waiting in whatever conversation opens next.
        self.confirming_delete = None;
        match &mut self.mode {
            // First Esc closes the `/` filter box; otherwise fall through to the
            // app's back/menu behaviour.
            CmailMode::Conversations => self
                .clear_conversation_filter()
                .then_some(CmailIntent::None),
            CmailMode::Starting { .. } => {
                self.awaiting_start = None;
                self.mode = CmailMode::Conversations;
                Some(CmailIntent::CancelInput)
            }
            CmailMode::Conversation { conversation, .. } if self.composing => {
                // First Esc unfocuses the composer (keeping the draft); a second
                // Esc then leaves the conversation. Unfocusing is the input
                // going idle, so the typing flag comes down now rather than
                // ageing out (§ Typing Indicator).
                let conversation_id = conversation.conversation_id.clone();
                self.composing = false;
                Some(CmailIntent::TypingIdle { conversation_id })
            }
            CmailMode::Conversation { .. } => {
                self.reset_composer();
                self.mode = CmailMode::Conversations;
                Some(CmailIntent::BackToConversations)
            }
        }
    }

    fn start_new_conversation(&mut self) -> CmailIntent {
        self.awaiting_start = None;
        self.conv_filter = None;
        self.mode = CmailMode::Starting {
            username: String::new(),
        };
        CmailIntent::StartNew
    }

    /// Open the conversation currently selected in the (possibly filtered) view.
    fn open_selected_conversation(&self) -> CmailIntent {
        let view = self.conversation_view();
        view.get(self.conversations.selected)
            .and_then(|&i| self.conversations.items.get(i))
            .map(|c| CmailIntent::OpenConversation {
                conversation_id: c.conversation_id.clone(),
            })
            .unwrap_or(CmailIntent::None)
    }

    fn handle_conversations_key(&mut self, key: KeyEvent) -> CmailIntent {
        // Filter box open: printable keys narrow the list, nav moves within it.
        if self.conv_filter.is_some() {
            let ctrl = super::input::is_chord(&key);
            match key.code {
                KeyCode::Enter => return self.open_selected_conversation(),
                KeyCode::Backspace => {
                    if let Some(q) = self.conv_filter.as_mut() {
                        q.pop();
                    }
                    self.conversations.selected = 0;
                    return CmailIntent::None;
                }
                KeyCode::Char(c) if !ctrl => {
                    if let Some(q) = self.conv_filter.as_mut() {
                        q.push(c);
                    }
                    self.conversations.selected = 0;
                    return CmailIntent::None;
                }
                code => {
                    let len = self.conversation_view().len();
                    super::list_nav::navigate(code, &mut self.conversations.selected, len, false);
                    return CmailIntent::None;
                }
            }
        }

        if self.conversations.loading {
            return match key.code {
                KeyCode::Char('n') => self.start_new_conversation(),
                _ => CmailIntent::None,
            };
        }
        match key.code {
            KeyCode::Char('n') => self.start_new_conversation(),
            KeyCode::Char('/') => {
                self.conv_filter = Some(String::new());
                self.conversations.selected = 0;
                CmailIntent::None
            }
            KeyCode::Char('r') => {
                self.conversations.items.clear();
                self.conversations.selected = 0;
                self.conversations.loading = true;
                self.conversations.error = None;
                CmailIntent::RefreshConversations
            }
            KeyCode::Enter => self.open_selected_conversation(),
            code => {
                let len = self.conversation_view().len();
                super::list_nav::navigate(code, &mut self.conversations.selected, len, false);
                CmailIntent::None
            }
        }
    }

    pub fn apply_conversations(&mut self, result: Result<Vec<CmailConversation>, String>) {
        self.conversations.loading = false;
        self.conversations.loaded = true;
        match result {
            Ok(items) => {
                self.conversations.items = items;
                self.conversations.selected = self
                    .conversations
                    .selected
                    .min(self.conversations.items.len().saturating_sub(1));
                self.conversations.error = None;
            }
            Err(msg) => self.conversations.error = Some(msg),
        }
    }

    pub fn open_conversation(&mut self, conversation_id: &str) {
        if let Some(conversation) = self
            .conversations
            .items
            .iter()
            .find(|c| c.conversation_id == conversation_id)
            .cloned()
        {
            self.reset_composer();
            self.confirming_delete = None;
            self.mode = CmailMode::Conversation {
                conversation,
                messages: TabState::loading(),
            };
        }
    }

    /// A conversation was started. Opens it, and answers with its id, if the
    /// reader is still waiting for this one; otherwise it only joins the list,
    /// since opening it would take over the thread they went to instead, and
    /// what they are typing there.
    pub fn apply_started(
        &mut self,
        start: u64,
        result: Result<CmailConversation, String>,
    ) -> Option<String> {
        let waiting = self.awaiting_start == Some(start);
        if waiting {
            self.awaiting_start = None;
        }
        match result {
            Ok(conversation) => {
                let id = conversation.conversation_id.clone();
                if let Some(existing) = self
                    .conversations
                    .items
                    .iter_mut()
                    .find(|c| c.conversation_id == id)
                {
                    *existing = conversation.clone();
                } else {
                    self.conversations.items.insert(0, conversation.clone());
                    if waiting {
                        self.conversations.selected = 0;
                    } else if self.conversations.items.len() > 1 {
                        self.conversations.selected += 1;
                    }
                }
                if !waiting {
                    return None;
                }
                self.reset_composer();
                self.mode = CmailMode::Conversation {
                    conversation,
                    messages: TabState::loading(),
                };
                Some(id)
            }
            Err(_) if !waiting => None,
            Err(msg) => {
                self.mode = CmailMode::Starting {
                    username: String::new(),
                };
                self.conversations.error = Some(msg);
                None
            }
        }
    }

    /// Apply a message fetch. `initial` distinguishes a fresh load / refresh /
    /// post-send reload (`before` was `None`, replaces the list and jumps to the
    /// newest) from a scroll-back page (`before` was set, prepends older
    /// messages). Routing on the caller's intent rather than on `loaded` is what
    /// keeps a post-send reload from being mistaken for an older-page prepend.
    pub fn apply_messages(
        &mut self,
        conversation_id: &str,
        initial: bool,
        result: Result<(Vec<CmailMessage>, Option<String>), String>,
    ) {
        let CmailMode::Conversation {
            conversation,
            messages,
        } = &mut self.mode
        else {
            return;
        };
        if conversation.conversation_id != conversation_id {
            return;
        }
        if initial {
            // As in cIRC: a page that left before a delete landed must not
            // bring the text back (§ Delete a Message).
            let deleted: HashSet<String> = messages
                .items
                .iter()
                .filter(|m| m.extras.deleted)
                .map(|m| m.id.clone())
                .collect();
            messages.apply_initial(result);
            for m in &mut messages.items {
                if deleted.contains(&m.id) && !m.extras.deleted {
                    tombstone(m);
                }
            }
            if !messages.items.is_empty() {
                messages.selected = messages.items.len() - 1;
            }
        } else {
            apply_older_messages(messages, result);
        }
    }

    /// Merge messages that arrived over the live RTDB stream into the open
    /// conversation, de-duped by id and kept in timestamp order. If the view was
    /// pinned to the newest message it follows the new tail; otherwise the
    /// caller's scroll position is preserved.
    #[cfg(test)]
    pub fn apply_live(&mut self, conversation_id: &str, incoming: Vec<CmailMessage>) {
        self.apply_live_updates(
            conversation_id,
            incoming.into_iter().map(CmailMessageUpdate::Full).collect(),
        );
    }

    /// [`Self::apply_live`] for the stream's mixed updates: whole messages are
    /// merged as there, and a patch (how a delete can arrive, v0.9.8) is
    /// folded into the message it names. A patch for a message not held is
    /// dropped rather than shown as a nameless half-message.
    /// Returns whether a message from the other participant arrived that was
    /// not held before: the open thread has unread mail again, which the shell
    /// clears (§ Mark as Read) since the reader is looking at it.
    pub fn apply_live_updates(
        &mut self,
        conversation_id: &str,
        updates: Vec<CmailMessageUpdate>,
    ) -> bool {
        let (other, messages) = match &mut self.mode {
            CmailMode::Conversation {
                conversation,
                messages,
            } if conversation.conversation_id == conversation_id => {
                (&conversation.other_user, messages)
            }
            _ => return false,
        };
        let mut fresh: Vec<CmailMessage> = Vec::new();
        for update in updates {
            match update {
                // A delete cannot be undone (§ Delete a Message), so a copy
                // from before it, such as a poll that left before the delete
                // landed, must not bring the text back.
                CmailMessageUpdate::Full(m)
                    if messages
                        .items
                        .iter()
                        .any(|held| held.id == m.id && held.extras.deleted)
                        && !m.extras.deleted => {}
                CmailMessageUpdate::Full(m) if !m.id.is_empty() => fresh.push(m),
                CmailMessageUpdate::Full(_) => {}
                CmailMessageUpdate::Partial { id, patch } => {
                    if let Some(held) = messages.items.iter_mut().find(|m| m.id == id) {
                        patch.apply_to(held);
                    }
                }
            }
        }
        if fresh.is_empty() {
            return false;
        }
        let incoming = fresh
            .iter()
            .any(|m| sent_by(m, other) && !messages.items.iter().any(|held| held.id == m.id));
        let was_at_bottom =
            messages.items.is_empty() || messages.selected + 1 >= messages.items.len();
        // A notice has no id, so anchoring on one would find the first notice
        // in the thread rather than the row the reader was on.
        let selected_id = messages
            .items
            .get(messages.selected)
            .map(|m| m.id.clone())
            .filter(|id| !id.is_empty());
        for msg in fresh {
            if let Some(existing) = messages.items.iter_mut().find(|m| m.id == msg.id) {
                *existing = msg;
            } else {
                messages.items.push(msg);
            }
        }
        messages.items.sort_by_key(|m| m.timestamp);
        messages.loading = false;
        messages.loaded = true;
        if was_at_bottom {
            messages.selected = messages.items.len().saturating_sub(1);
        } else if let Some(id) = selected_id {
            if let Some(pos) = messages.items.iter().position(|m| m.id == id) {
                messages.selected = pos;
            }
        }
        incoming
    }

    /// Resolve a send. On success the matching optimistic `outgoing` entry is
    /// dropped (the real message arrives on the reload/echo) and the caller is
    /// told to reload (`true`). On failure that entry is marked `failed` so it
    /// stays visible with a retry hint. `content` correlates the result to the
    /// optimistic entry (FIFO among equal contents).
    pub fn finish_send(
        &mut self,
        conversation_id: &str,
        content: &str,
        result: Result<(), String>,
    ) -> bool {
        let CmailMode::Conversation { conversation, .. } = &self.mode else {
            return false;
        };
        if conversation.conversation_id != conversation_id {
            return false;
        }
        match result {
            Ok(()) => {
                self.clear_outgoing(content);
                if let CmailMode::Conversation { messages, .. } = &mut self.mode {
                    messages.loading = true;
                    messages.error = None;
                }
                true
            }
            Err(_) => {
                if let Some(o) = self
                    .outgoing
                    .iter_mut()
                    .find(|o| !o.failed && o.content == content)
                {
                    o.failed = true;
                }
                false
            }
        }
    }

    pub fn render(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        theme: &Theme,
        picker: Option<&Picker>,
    ) {
        match &self.mode {
            CmailMode::Conversations | CmailMode::Starting { .. } => {
                self.render_conversations(frame, area, theme)
            }
            CmailMode::Conversation { .. } => self.render_conversation(frame, area, theme, picker),
        }
    }

    fn render_conversations(&self, frame: &mut Frame<'_>, area: Rect, theme: &Theme) {
        let title = match &self.mode {
            CmailMode::Starting { .. } => " cs-tui • c-mail • new conversation ",
            _ => " cs-tui • c-mail ",
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(theme.border_style())
            .title(Span::styled(title, theme.heading_style()));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let input_rows = matches!(self.mode, CmailMode::Starting { .. });
        let constraints = if input_rows {
            vec![
                Constraint::Min(1),
                Constraint::Length(2),
                Constraint::Length(1),
            ]
        } else {
            vec![Constraint::Min(1), Constraint::Length(1)]
        };
        let layout = Layout::default()
            .direction(Direction::Vertical)
            .constraints(constraints)
            .split(inner);
        let visible = self.conversation_view();
        let empty = if self.conv_filter.is_some() {
            "no matches · esc to clear"
        } else {
            "no conversations · n new"
        };
        list::render_body(
            frame,
            layout[0],
            theme,
            &self.conversations,
            &visible,
            empty,
            |c| conversation_item(c, theme),
        );
        let status_idx = if input_rows { 2 } else { 1 };
        if let CmailMode::Starting { username } = &self.mode {
            let prompt = Paragraph::new(Line::from(vec![
                Span::styled("username: ", theme.muted_style()),
                Span::styled(username.clone(), theme.base()),
            ]));
            frame.render_widget(prompt, layout[1]);
        }
        let status_line = if input_rows {
            Line::from(Span::styled(
                "enter start · esc cancel",
                theme.muted_style(),
            ))
        } else if let Some(q) = &self.conv_filter {
            Line::from(vec![
                Span::styled("/", theme.accent_style()),
                Span::styled(q.clone(), theme.base()),
                Span::styled("▏", theme.accent_style()),
                Span::styled("  enter open · esc clear", theme.muted_style()),
            ])
        } else {
            Line::from(Span::styled(
                "enter open · n new · / filter · r refresh · esc menu",
                theme.muted_style(),
            ))
        };
        frame.render_widget(Paragraph::new(status_line), layout[status_idx]);
    }

    fn render_conversation(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        theme: &Theme,
        picker: Option<&Picker>,
    ) {
        let CmailMode::Conversation {
            conversation,
            messages,
        } = &self.mode
        else {
            return;
        };
        let other = &conversation.other_user;
        let name = display_name_of(other);
        let mut title = if name != other.username {
            format!(" cs-tui • c-mail • {name} (@{}) ", other.username)
        } else {
            format!(" cs-tui • c-mail • @{} ", other.username)
        };
        if other.deleted {
            title = format!("{}• deleted account ", title.trim_end());
        }
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(theme.border_style())
            .title(Span::styled(title, theme.heading_style()));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let out_rows = self.outgoing_rows();
        // The indicator only claims a row while it is live, so an idle thread
        // renders exactly as it did before there was one.
        let typing = self.typing_label(now_epoch_millis());
        let typing_rows = u16::from(typing.is_some());
        // The composer grows as the draft soft-wraps, but never past the point
        // where the conversation it belongs to would be squeezed out. One row
        // of hints sits under it either way.
        let cap = composer::max_rows(&self.draft)
            .min(
                inner
                    .height
                    .saturating_sub(out_rows + typing_rows + composer::MIN_CHAT_ROWS + 1),
            )
            .max(1);
        let footer_rows = if self.composing {
            self.composer_rows(inner.width, cap) + 1
        } else {
            1
        };
        let layout = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(1),
                Constraint::Length(out_rows),
                Constraint::Length(typing_rows),
                Constraint::Length(footer_rows),
            ])
            .split(inner);

        let visible: Vec<usize> = (0..messages.items.len()).collect();
        let unread_from = first_unread_index(&messages.items, other, conversation.unread_count);
        // Wrap each body to the pane's content width: the list reserves a 2-col
        // highlight gutter and every body row carries a 2-space indent, so the
        // text flows within `width - 4`.
        let body_width = (layout[0].width as usize).saturating_sub(4).max(1);
        // No single message may exceed the pane. ratatui's `List` renders an
        // over-tall item as NOTHING, blanking the whole conversation, so a long
        // enough DM would hide the entire thread. One row is left for the
        // message's own header.
        let body_cap = (layout[0].height as usize).saturating_sub(1).max(1);
        // Same gate as cIRC: a graphics-capable terminal, images on, and a pane
        // tall enough that reserving rows still leaves the thread readable.
        let image_rows: Option<u16> = picker.filter(|_| layout[0].height > 6).map(|_| {
            crate::config::get()
                .image_height
                .min(layout[0].height / 2)
                .max(1)
        });
        let body_layout = chat::BodyLayout::new(body_width).with_max_rows(body_cap);
        // Per message rather than per pane, so a failed fetch can opt one
        // message out and get its `[image]` chip back instead of a blank band.
        let rows_for = |m: &CmailMessage| -> Option<u16> {
            let cap = image_rows?;
            let url = chat::inline_image_url(&m.extras)?;
            if self.image_failed.borrow().contains(&url) {
                return None;
            }
            Some(cap)
        };
        let heights = message_row_heights(&messages.items, unread_from, body_layout, &rows_for);
        let content_rows: usize = heights.iter().map(|&h| usize::from(h)).sum();
        // A thread shorter than the pane sits on the composer and grows down
        // from the title, rather than opening stranded at the bottom of an
        // otherwise empty screen.
        let messages_area = bottom_aligned_messages_area(layout[0], content_rows);
        // Once it overflows, the pane keeps its full height and scrolls by
        // *row*: whatever message the top edge lands in is drawn short. ratatui's
        // `List` tiles whole items and cannot do that itself, so it left the rows
        // the next message up didn't fit in blank — and how many that was fell
        // out of the pane height and the message heights alone, so nothing the
        // reader could do closed the band. (The same fix cIRC needed; see
        // [`list::row_window`].)
        let win = list::row_window(
            &heights,
            messages.selected,
            (messages.list_offset(), messages.top_clip()),
            messages_area.height,
        );
        messages.set_window(win.first, win.top);
        // `render_body` calls the item closure for every message in order each
        // frame, so a couple of `Cell`s let us inject day separators and a single
        // "new" divider without an extra pass or breaking selection indices.
        let now_local = time::OffsetDateTime::now_utc().to_offset(crate::config::get().tz_offset);
        let last_day: std::cell::Cell<Option<(i32, u16)>> = std::cell::Cell::new(None);
        let idx = std::cell::Cell::new(0usize);
        // How many separator lines this screen injected above each message's
        // own body. Recorded as the closure runs rather than recomputed
        // afterwards: the day-separator rule lives in the closure, and a second
        // copy of it would be free to drift from the one that actually drew.
        let lead_lines: RefCell<Vec<u16>> = RefCell::new(Vec::new());
        list::render_body_indexed(
            frame,
            messages_area,
            theme,
            messages,
            &visible,
            "no messages yet — c to compose",
            |pos, m| {
                let mut lines: Vec<Line<'static>> = Vec::new();
                if let Some(t) = local_datetime(m.timestamp) {
                    let key = day_key(t);
                    if last_day.get() != Some(key) {
                        last_day.set(Some(key));
                        lines.push(separator_line(&day_separator_label(t, now_local), theme));
                    }
                }
                if unread_from == Some(idx.get()) {
                    lines.push(separator_line("new", theme));
                }
                idx.set(idx.get() + 1);
                lead_lines
                    .borrow_mut()
                    .push(u16::try_from(lines.len()).unwrap_or(u16::MAX));
                // Reveal state is per message and per reader, so it rides on the
                // layout handed to this one body.
                let item_layout = body_layout.with_revealed(self.revealed.contains(&m.id));
                let item_layout = match rows_for(m) {
                    Some(rows) => item_layout.with_image_rows(rows),
                    None => item_layout,
                };
                lines.extend(message_lines(m, other, theme, item_layout));
                // The pane edges cut rows, not messages. Head before tail, so a
                // message cut at *both* ends (one taller than the whole pane)
                // still loses the right rows — and a day separator, being the
                // topmost row this message drew, goes over the top edge with it.
                if pos == win.first {
                    lines.drain(..usize::from(win.top).min(lines.len()));
                }
                if pos == win.last {
                    let keep = lines.len().saturating_sub(usize::from(win.bottom));
                    lines.truncate(keep);
                }
                ListItem::new(lines)
            },
        );
        let layout_of = |m: &CmailMessage| {
            let layout = body_layout.with_revealed(self.revealed.contains(&m.id));
            match rows_for(m) {
                Some(rows) => layout.with_image_rows(rows),
                None => layout,
            }
        };
        let pane_top = i32::from(messages_area.y);
        let pane_bottom = pane_top + i32::from(messages_area.height);
        // The first message may be cut off at the top, so its rows begin *above*
        // the pane. Signed, because a thread drawn near the top of the screen can
        // lose more rows than the pane's own y.
        let mut y = pane_top - i32::from(win.top);
        let mut drawn: Vec<(&CmailMessage, i32)> = Vec::new();
        for (n, m) in messages.items.iter().enumerate().skip(win.first) {
            if y >= pane_bottom {
                break;
            }
            // Separators, then the speaker header, then the body.
            let lead = lead_lines.borrow().get(n).copied().unwrap_or(0);
            drawn.push((m, y + i32::from(lead) + 1));
            y += i32::from(heights.get(n).copied().unwrap_or(0));
        }
        // Paint each reserved gap, now the list has settled. Positions come
        // from the same `heights` the pane was laid out with, plus the
        // separator count the closure just recorded, so a day divider above a
        // picture shifts it by exactly as much as it shifted the text.
        if let (Some(picker), Some(rows_reserved)) = (picker, image_rows) {
            let target = Size::new(u16::try_from(body_width).unwrap_or(u16::MAX), rows_reserved);
            let mut protocols = self.image_protocols.borrow_mut();
            let bytes = self.image_bytes.borrow();
            for &(m, body_top) in &drawn {
                if let Some((url, above, gap_rows)) =
                    chat::image_gap(chat::ChatMessage::from(m), layout_of(m))
                {
                    let top = body_top + i32::from(above);
                    // Clipped at the bottom only: the encoder builds a block of
                    // rows top-down, so a band the pane cuts into from *above*
                    // is left out rather than drawn from the wrong row. It is
                    // back whole as soon as its message is.
                    let visible_rows =
                        u16::try_from(pane_bottom - top).map_or(0, |room| gap_rows.min(room));
                    if top >= pane_top && top < pane_bottom && visible_rows > 0 {
                        let stale = protocols
                            .get(&url)
                            .is_none_or(|(_, built)| *built != target);
                        if stale {
                            if let Some(raw) = bytes.get(&url) {
                                match super::images::decode_bounded(raw).and_then(|img| {
                                    picker
                                        .new_protocol(
                                            img,
                                            target,
                                            Resize::Fit(super::images::filter()),
                                        )
                                        .map_err(|e| e.to_string())
                                }) {
                                    Ok(proto) => {
                                        protocols.insert(url.clone(), (proto, target));
                                    }
                                    Err(e) => {
                                        // Not tried again on every redraw, and
                                        // the `[image]` chip comes back.
                                        tracing::debug!(error = %e, url = %url, "cmail image encode failed");
                                        self.note_image_failed(&url);
                                    }
                                }
                            }
                        }
                        if let Some((proto, _)) = protocols.get(&url) {
                            let img_area = Rect::new(
                                messages_area.x.saturating_add(4),
                                u16::try_from(top).unwrap_or(u16::MAX),
                                target.width,
                                visible_rows,
                            );
                            frame.render_widget(Image::new(proto).allow_clipping(true), img_area);
                        }
                    }
                }
            }
        }

        // Attachment chips become clickable once the pane has drawn, each where
        // its own message put it, with the very layout that drew it: a pane-wide
        // one still listed the `[image]` chip that a drawn picture replaces, and
        // the next message's chip then opened that picture. Gated on the
        // `hyperlinks` config like every other OSC 8 surface in the client.
        if crate::config::get().hyperlinks {
            for &(m, body_top) in &drawn {
                chat::link_chips(
                    frame.buffer_mut(),
                    messages_area,
                    body_top,
                    chat::ChatMessage::from(m),
                    layout_of(m),
                );
            }
        }

        if out_rows > 0 {
            self.render_outgoing(frame, layout[1], theme);
        }
        if let Some(label) = typing {
            self.render_typing(frame, layout[2], theme, &label);
        }
        let scrolled_up = messages.selected + 1 < messages.items.len();
        self.render_conversation_footer(
            frame,
            layout[3],
            theme,
            messages.next_cursor.is_some(),
            scrolled_up,
        );
    }

    /// Draw the live "…is typing" line, between the pending-send strip and the
    /// composer so it sits where the next message will appear.
    fn render_typing(&self, frame: &mut Frame<'_>, area: Rect, theme: &Theme, label: &str) {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!("  {label}"),
                theme.muted_style().add_modifier(Modifier::ITALIC),
            ))),
            area,
        );
    }

    /// Height (rows) the optimistic-outgoing strip needs: one line per pending
    /// message, capped, plus an overflow line.
    fn outgoing_rows(&self) -> u16 {
        let n = self.outgoing.len();
        if n == 0 {
            return 0;
        }
        (n.min(MAX_OUTGOING_ROWS) + usize::from(n > MAX_OUTGOING_ROWS)) as u16
    }

    /// Rows the wrapped draft needs (up to `cap`), i.e. the footer's top half
    /// while the composer is focused.
    ///
    /// [`render_conversation`](Self::render_conversation) sizes the layout with
    /// this and [`render_conversation_footer`](Self::render_conversation_footer)
    /// fills it, both from the same `(draft, width, cap)`, so the two can't
    /// disagree about the height.
    ///
    /// The caret sits at the end of the draft: unlike cIRC's composer this one
    /// has no caret keys, because Home/End and the arrows scroll the thread
    /// while it stays focused.
    fn composer_rows(&self, width: u16, cap: u16) -> u16 {
        composer::layout(
            &self.draft,
            self.draft.chars().count(),
            composer::width(width),
            usize::from(cap),
            "",
        )
        .rows as u16
    }

    fn render_outgoing(&self, frame: &mut Frame<'_>, area: Rect, theme: &Theme) {
        let mut lines: Vec<Line<'static>> = Vec::new();
        for o in self.outgoing.iter().take(MAX_OUTGOING_ROWS) {
            let status = if o.failed {
                Span::styled(" ✗ not sent · ctrl+r retry", theme.error_style())
            } else {
                Span::styled(" · sending…", theme.muted_style())
            };
            let preview = one_line_preview(&o.content, 48);
            lines.push(Line::from(vec![
                Span::styled("→ you", theme.accent_style()),
                status,
                Span::styled(format!(": {preview}"), theme.muted_style()),
            ]));
        }
        if self.outgoing.len() > MAX_OUTGOING_ROWS {
            lines.push(Line::from(Span::styled(
                format!("  … +{} more", self.outgoing.len() - MAX_OUTGOING_ROWS),
                theme.muted_style(),
            )));
        }
        frame.render_widget(Paragraph::new(lines), area);
    }

    fn render_conversation_footer(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        theme: &Theme,
        has_older: bool,
        scrolled_up: bool,
    ) {
        if self.composing {
            // `render_conversation` sized this area as the composer's rows plus
            // the hint, so everything above the last row belongs to the draft.
            let rows = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Min(1), Constraint::Length(1)])
                .split(area);
            // Soft-wrapped over the rows reserved for it, exactly as cIRC's
            // composer is: a draft wider than the pane flows onto further rows
            // instead of running off the right edge, and a line break (typed,
            // pasted or from the expanded editor) starts a row of its own.
            let view = composer::layout(
                &self.draft,
                self.draft.chars().count(),
                composer::width(rows[0].width),
                usize::from(rows[0].height),
                "",
            );
            frame.render_widget(Paragraph::new(composer::lines(&view, theme)), rows[0]);
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    "enter send · alt+enter new line · ctrl+e editor · esc unfocus",
                    theme.muted_style(),
                ))),
                rows[1],
            );
        } else if self.confirming_delete.is_some() {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    "delete this message? it can't be undone · y=yes, any other key=cancel",
                    theme.warning_style(),
                ))),
                area,
            );
        } else {
            let mut hint = String::from("c compose · ");
            if scrolled_up {
                hint.push_str("end ↓ newest · ");
            }
            if has_older {
                hint.push_str("scroll up for older · ");
            }
            // Offer `o` and `v` only where they do something, so the line stays
            // short and never promises an action the selection can't take.
            if let Some(m) = self.selected_message() {
                if !matches!(
                    chat::open_action(&m.extras, &m.content),
                    chat::OpenAction::None
                ) {
                    hint.push_str("o open · ");
                }
                if chat::can_reveal(&m.extras) {
                    hint.push_str(if self.revealed.contains(&m.id) {
                        "v hide · "
                    } else {
                        "v reveal · "
                    });
                }
            }
            if self.selected_deletable_id().is_some() {
                hint.push_str("d delete · ");
            }
            hint.push_str("r refresh · esc back");
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(hint, theme.muted_style()))),
                area,
            );
        }
    }

    fn handle_conversation_key(&mut self, key: KeyEvent) -> CmailIntent {
        let conversation_id = match &self.mode {
            CmailMode::Conversation { conversation, .. } => conversation.conversation_id.clone(),
            _ => return CmailIntent::None,
        };
        let ctrl = super::input::is_chord(&key);

        // Ctrl+R retries failed optimistic sends, from either sub-mode.
        if ctrl && key.code == KeyCode::Char('r') {
            let contents: Vec<String> = self
                .outgoing
                .iter()
                .filter(|o| o.failed)
                .map(|o| o.content.clone())
                .collect();
            if contents.is_empty() {
                return CmailIntent::None;
            }
            for o in self.outgoing.iter_mut().filter(|o| o.failed) {
                o.failed = false;
            }
            return CmailIntent::RetryFailed {
                conversation_id,
                contents,
            };
        }

        if self.composing {
            self.handle_composing_key(key, &conversation_id, ctrl)
        } else {
            self.handle_browse_key(key, &conversation_id)
        }
    }

    fn handle_composing_key(
        &mut self,
        key: KeyEvent,
        conversation_id: &str,
        ctrl: bool,
    ) -> CmailIntent {
        match key.code {
            // A line break (v0.9.1 § Send a Message). First, so `Alt+Enter`
            // never reaches the send arm below, which takes any Enter.
            _ if composer::is_newline_key(&key) => {
                self.draft.push('\n');
                self.typing_signal(conversation_id)
            }
            // Expand into the full editor, prefilled with the current draft.
            KeyCode::Char('e') if ctrl => CmailIntent::StartCompose {
                conversation_id: conversation_id.to_string(),
                draft: self.draft.clone(),
            },
            KeyCode::Enter => {
                // An `/art` draft keeps its leading spaces, which are the
                // picture; everything else is trimmed as it always was.
                let content = super::art::send_content(&self.draft);
                if content.trim().is_empty() {
                    return CmailIntent::None;
                }
                // The server posts anything it does not recognize as literal
                // text, so a typo'd command becomes a message reading "/dcie"
                // in the conversation. Refuse it here instead. Names only; bad
                // syntax in a real command still goes for its 400.
                if !super::commands::is_known(&content, super::commands::Surface::Cmail) {
                    let word = super::commands::command_word(&content).to_string();
                    return CmailIntent::Warn(format!("unknown command: {word}"));
                }
                // The two message limits (v0.9.1 § Send a Message), each a
                // warning with the draft kept. Length first: over 2048
                // characters the API refuses the send outright, and it would
                // land in the outgoing strip as a failure a retry cannot fix.
                // `/art` reached C-Mail in v0.9.8 with the same 80 by 25 canvas
                // (§ Commands), checked first for the reason cIRC does: any
                // picture inside it is under the length limit too.
                let art = super::art::is_art_draft(&content);
                if art {
                    if let Some(warning) = super::art::art_canvas_notice(&content) {
                        return CmailIntent::Warn(warning);
                    }
                }
                if let Some(warning) = composer::length_limit_notice(&content) {
                    return CmailIntent::Warn(warning);
                }
                // Past ten lines the server runs the rest together rather than
                // refusing. Art keeps its own canvas instead, checked above. No
                // exemption for a styled message: only cIRC's section says its
                // line breaks become spaces.
                if !art {
                    if let Some(notice) =
                        composer::line_limit_notice(&content, super::commands::Surface::Cmail)
                    {
                        return CmailIntent::Warn(notice);
                    }
                }
                // Show it immediately; the echo/reload replaces it.
                self.outgoing.push(Outgoing {
                    content: content.clone(),
                    failed: false,
                });
                self.draft.clear();
                CmailIntent::SendMessage {
                    conversation_id: conversation_id.to_string(),
                    content,
                }
            }
            KeyCode::Backspace => {
                self.draft.pop();
                self.typing_signal(conversation_id)
            }
            // Scroll the thread while keeping the composer focused.
            KeyCode::Up
            | KeyCode::Down
            | KeyCode::PageUp
            | KeyCode::PageDown
            | KeyCode::Home
            | KeyCode::End => self.scroll_messages(key.code, conversation_id),
            KeyCode::Char(c) if !ctrl => {
                self.draft.push(c);
                self.typing_signal(conversation_id)
            }
            _ => CmailIntent::None,
        }
    }

    /// What the draft's new state says about the typing flag: still composing,
    /// or gone idle because the draft is now empty (§ Typing Indicator).
    ///
    /// Deliberately clock-free. The shell throttles the calls and runs the
    /// heartbeat, so all this owes it is the fact that a key landed.
    fn typing_signal(&self, conversation_id: &str) -> CmailIntent {
        let conversation_id = conversation_id.to_string();
        if self.draft.trim().is_empty() {
            CmailIntent::TypingIdle { conversation_id }
        } else {
            CmailIntent::TypingActive { conversation_id }
        }
    }

    fn handle_browse_key(&mut self, key: KeyEvent, conversation_id: &str) -> CmailIntent {
        // Two-step delete: `d` armed it and only `y` goes through; anything
        // else cancels, as everywhere else in the app.
        if let Some(message_id) = self.confirming_delete.take() {
            return if key.code == KeyCode::Char('y') {
                CmailIntent::DeleteMessage {
                    conversation_id: conversation_id.to_string(),
                    message_id,
                }
            } else {
                CmailIntent::None
            };
        }
        match key.code {
            // `d` deletes the selected message when it is the reader's own
            // (v0.9.8 § Delete a Message: the other person's is a `403`).
            KeyCode::Char('d') => match self.selected_deletable_id() {
                Some(message_id) if crate::config::get().confirm_deletes => {
                    self.confirming_delete = Some(message_id);
                    CmailIntent::None
                }
                Some(message_id) => CmailIntent::DeleteMessage {
                    conversation_id: conversation_id.to_string(),
                    message_id,
                },
                None if self.selected_message().is_some_and(|m| !self.is_from_me(m)) => {
                    CmailIntent::Warn("you can only delete your own messages".to_string())
                }
                None => CmailIntent::None,
            },
            // `i` is deliberately not bound here: the shell's global inline-image
            // toggle claims it on every screen that isn't capturing text, so an
            // arm for it would never run.
            KeyCode::Char('c') | KeyCode::Enter => {
                self.composing = true;
                CmailIntent::None
            }
            // `o` plays the selected message's track, or opens its picture.
            KeyCode::Char('o') => self.open_selected_attachment(),
            // `v` reveals (or re-hides) the selected message's spoiler.
            KeyCode::Char('v') => self.toggle_selected_spoiler(),
            KeyCode::Char('r') => {
                if let CmailMode::Conversation { messages, .. } = &mut self.mode {
                    messages.items.clear();
                    messages.selected = 0;
                    messages.next_cursor = None;
                    messages.loading = true;
                    messages.loaded = false;
                    messages.error = None;
                }
                CmailIntent::OpenConversation {
                    conversation_id: conversation_id.to_string(),
                }
            }
            code => self.scroll_messages(code, conversation_id),
        }
    }

    /// `o`: hand the selected message's track to the jukebox, or its picture to
    /// the desktop opener. Nothing to open is a no-op, not an error toast.
    fn open_selected_attachment(&self) -> CmailIntent {
        let Some(m) = self.selected_message() else {
            return CmailIntent::None;
        };
        match chat::open_action(&m.extras, &m.content) {
            chat::OpenAction::Play(track) => CmailIntent::PlayJukebox(track),
            chat::OpenAction::Open(url) => CmailIntent::OpenUrl(url),
            chat::OpenAction::None => CmailIntent::None,
        }
    }

    /// `v`: reveal the selected message's spoiler or, for one a text style
    /// rewrites, the original; again to undo it.
    ///
    /// Only messages it changes anything about respond, so the key cannot
    /// silently mark an ordinary message as read-through.
    fn toggle_selected_spoiler(&mut self) -> CmailIntent {
        let Some(id) = self
            .selected_message()
            .filter(|m| chat::can_reveal(&m.extras))
            .map(|m| m.id.clone())
        else {
            return CmailIntent::None;
        };
        if !self.revealed.remove(&id) {
            self.revealed.insert(id);
        }
        CmailIntent::None
    }

    /// Move the message selection / trigger an older-page load. Shared by browse
    /// and composing modes (composing passes only arrow/page keys).
    fn scroll_messages(&mut self, code: KeyCode, conversation_id: &str) -> CmailIntent {
        let CmailMode::Conversation { messages, .. } = &mut self.mode else {
            return CmailIntent::None;
        };
        if messages.loading {
            return CmailIntent::None;
        }
        match code {
            KeyCode::Home => messages.selected = 0,
            KeyCode::End => messages.selected = messages.items.len().saturating_sub(1),
            KeyCode::Up | KeyCode::Char('k') | KeyCode::PageUp
                if messages.selected == 0 && messages.next_cursor.is_some() =>
            {
                messages.loading = true;
                let before = messages.next_cursor.as_deref().and_then(|s| s.parse().ok());
                return CmailIntent::LoadOlder {
                    conversation_id: conversation_id.to_string(),
                    before,
                };
            }
            other => {
                super::list_nav::navigate(
                    other,
                    &mut messages.selected,
                    messages.items.len(),
                    false,
                );
            }
        }
        CmailIntent::None
    }
}

impl Default for CmailScreen {
    fn default() -> Self {
        Self::new()
    }
}

fn handle_starting_key(key: KeyEvent, username: &mut String) -> CmailIntent {
    match key.code {
        KeyCode::Esc => CmailIntent::CancelInput,
        KeyCode::Enter => {
            let trimmed = username.trim().trim_start_matches('@').to_string();
            if trimmed.is_empty() {
                CmailIntent::None
            } else {
                CmailIntent::SubmitNew { username: trimmed }
            }
        }
        KeyCode::Backspace => {
            username.pop();
            CmailIntent::None
        }
        KeyCode::Char(c) if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT => {
            username.push(c);
            CmailIntent::None
        }
        _ => CmailIntent::None,
    }
}

fn apply_older_messages(
    messages: &mut TabState<CmailMessage>,
    result: Result<(Vec<CmailMessage>, Option<String>), String>,
) {
    messages.loading = false;
    match result {
        Ok((mut older, cursor)) => {
            // Never a message already held: a repeated page (a second load
            // asked for while the first was in flight) must not double the
            // history. See the cIRC twin of this function.
            let held: std::collections::HashSet<&str> = messages
                .items
                .iter()
                .map(|m| m.id.as_str())
                .filter(|id| !id.is_empty())
                .collect();
            older.retain(|m| m.id.is_empty() || !held.contains(m.id.as_str()));
            let added = older.len();
            older.append(&mut messages.items);
            messages.items = older;
            messages.selected = messages.selected.saturating_add(added);
            messages.shift_offset(added);
            messages.next_cursor = cursor;
            messages.error = None;
        }
        Err(msg) => messages.error = Some(msg),
    }
}

/// The item index at which the "── new ──" divider should be drawn, given the
/// conversation's `unread_count`. v0.8.4 has no per-message read flag, so this is
/// derived: the divider sits before the oldest of the last `unread_count`
/// messages the other participant sent. `None` when there's nothing unread.
fn first_unread_index(
    messages: &[CmailMessage],
    other: &CmailUser,
    unread_count: u32,
) -> Option<usize> {
    if unread_count == 0 {
        return None;
    }
    let mut remaining = unread_count;
    for (i, m) in messages.iter().enumerate().rev() {
        if message_from_other(m, other) {
            remaining -= 1;
            if remaining == 0 {
                return Some(i);
            }
        }
    }
    None
}

/// The rendered height of every message in the thread, in the order the list
/// draws them: the day separator and the single "new" divider that get folded
/// into the item, its header row, and its body.
///
/// The body is as tall as its wrapped text, decoded art and attachment chips
/// need, which is why this replaced a flat two rows per message: anything
/// taller than one line used to be measured short and clipped. Heights come
/// from [`chat::message_height`], which is derived from the same row list
/// [`chat::body_lines`] draws, so the measurement and the render cannot
/// disagree. Revealing a spoiler does not change a height, so the layout passed
/// here need not carry the reveal state.
fn message_row_heights(
    messages: &[CmailMessage],
    unread_from: Option<usize>,
    layout: chat::BodyLayout<'_>,
    image_rows: &dyn Fn(&CmailMessage) -> Option<u16>,
) -> Vec<u16> {
    let mut heights = Vec::with_capacity(messages.len());
    let mut last_day: Option<(i32, u16)> = None;
    for (i, m) in messages.iter().enumerate() {
        let mut extra = 0u16;
        if let Some(t) = local_datetime(m.timestamp) {
            let key = day_key(t);
            if last_day != Some(key) {
                last_day = Some(key);
                extra += 1;
            }
        }
        if unread_from == Some(i) {
            extra += 1;
        }
        // The very layout each message is drawn with, image band included. A
        // pane-wide layout here would measure a message that opted out of its
        // band (a failed fetch) as taller than it draws, and every row and
        // picture below it would drift.
        let item_layout = match image_rows(m) {
            Some(rows) => layout.with_image_rows(rows),
            None => layout,
        };
        let own = if is_local_notice(m) {
            // Drawn without a speaker row; measured by the function that draws.
            u16::try_from(notice_rows(m, &Theme::cyber(), layout).len()).unwrap_or(u16::MAX)
        } else {
            chat::message_height(m.into(), item_layout, 1)
        };
        heights.push(extra.saturating_add(own));
    }
    heights
}

pub(crate) fn bottom_aligned_messages_area(area: Rect, content_rows: usize) -> Rect {
    if content_rows == 0 || area.height == 0 {
        return area;
    }
    let rows = content_rows.min(u16::MAX as usize) as u16;
    if rows >= area.height {
        return area;
    }
    Rect {
        y: area.y + area.height - rows,
        height: rows,
        ..area
    }
}

fn conversation_item(c: &CmailConversation, theme: &Theme) -> ListItem<'static> {
    let when = c
        .last_message_at
        .map(format_epoch_millis_relative)
        .unwrap_or_default();
    let unread = if c.unread_count > 0 {
        format!(" · {} unread", c.unread_count)
    } else {
        String::new()
    };
    // The same content rules the message body applies (§ Message fields): a
    // caption that merely repeats its attachment URL is skipped, and a message
    // that is nothing but an attachment previews as its chip rather than as a
    // blank row. Flattened, since the preview has one row and the message may
    // have several lines (v0.9.1).
    let preview = c
        .last_message
        .as_ref()
        .map(|m| one_line(&chat::list_summary(&m.extras, &m.content)))
        .unwrap_or_else(|| "no messages yet".to_string());
    // Header: avatar + display name, with the @handle muted alongside when a
    // separate display name is set.
    let name = display_name_of(&c.other_user);
    let mut header = vec![
        avatar_span(&c.other_user),
        Span::styled(name.to_string(), theme.base()),
    ];
    if name != c.other_user.username {
        header.push(Span::styled(
            format!(" @{}", c.other_user.username),
            theme.muted_style(),
        ));
    }
    // A deleted account (v0.8.10 § List Conversations). The thread survives and
    // stays readable, so it is labelled rather than hidden.
    if c.other_user.deleted {
        header.push(Span::styled(" (deleted)", theme.muted_style()));
    }
    header.push(Span::styled(
        format!(" · {when}{unread}"),
        theme.muted_style(),
    ));
    ListItem::new(vec![
        Line::from(header),
        Line::from(Span::styled(format!("  {preview}"), theme.muted_style())),
    ])
}

/// Whether a message was sent by the other participant (vs. the local user).
fn message_from_other(m: &CmailMessage, other: &CmailUser) -> bool {
    (!other.user_id.is_empty() && m.sender_id == other.user_id)
        || (other.user_id.is_empty() && m.sender_username == other.username)
}

/// Whether a presence entry belongs to the other participant (vs. the local
/// user, whose own typing flag is published to the same node).
///
/// Either identifier is enough, and neither is guaranteed: the entry's user id
/// is the RTDB key, while a polled status may name only a username.
fn presence_from_other(entry: &CmailPresence, other: &CmailUser) -> bool {
    if !other.user_id.is_empty() && entry.user_id == other.user_id {
        return true;
    }
    !other.username.is_empty() && entry.username == other.username
}

/// One message: a header row naming the sender and its age, then the shared
/// chat body (§ Message fields).
///
/// The header stays even for a `/me` action, whose body row already names the
/// sender, because it is the only thing carrying the timestamp and the `→ you`
/// marker that tells the two sides of a 1:1 thread apart.
/// A local notice's rows. The theme changes their colour, never their number.
fn notice_rows(
    m: &CmailMessage,
    theme: &Theme,
    layout: chat::BodyLayout<'_>,
) -> Vec<Line<'static>> {
    chat::notice_lines(&m.content, m.sender_id == NOTICE_CONTINUED, theme, layout)
}

fn message_lines(
    m: &CmailMessage,
    other: &CmailUser,
    theme: &Theme,
    layout: chat::BodyLayout<'_>,
) -> Vec<Line<'static>> {
    if is_local_notice(m) {
        return notice_rows(m, theme, layout);
    }
    let when = format_epoch_millis_relative(m.timestamp);
    // The other side's messages align left with their name; the local user's own
    // outgoing messages are marked "you", accent-coloured and arrow-prefixed, so
    // the two sides of a 1:1 thread are distinct at a glance.
    let from_other = message_from_other(m, other);
    let (prefix, who, who_style) = if from_other {
        // Their name gets their stable avatar colour (same hue as the list
        // avatar), so the sender line stands out from the base-styled body.
        (
            "  ",
            display_name_of(other).to_string(),
            Style::default()
                .fg(avatar_color(&other.username))
                .add_modifier(Modifier::BOLD),
        )
    } else {
        ("→ ", "you".to_string(), theme.accent_style())
    };
    let header = vec![
        Span::styled(prefix, theme.muted_style()),
        Span::styled(who, who_style),
        Span::styled(format!(" · {when}"), theme.muted_style()),
    ];
    let mut lines = vec![Line::from(header)];
    // The body is the primary content, so it keeps the base style (only the
    // metadata line above is muted) and comes pre-wrapped and pre-indented:
    // never print `content` directly, since an empty caption, a caption that
    // repeats the attachment URL, base64 art and a text style all have to be
    // resolved first.
    lines.extend(chat::body_lines(m.into(), layout, theme));
    lines
}

/// A centred-ish separator line like `── Today ──` / `── new ──`, used between
/// day boundaries and before the first unread message.
fn separator_line(label: &str, theme: &Theme) -> Line<'static> {
    Line::from(Span::styled(
        format!("  ── {label} ──"),
        theme.muted_style(),
    ))
}

/// Now, in milliseconds since the Unix epoch: the clock a presence entry's
/// `timestamp` is on, and so the one the staleness rule is applied against.
fn now_epoch_millis() -> i64 {
    let millis = time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000;
    i64::try_from(millis).unwrap_or(i64::MAX)
}

/// The message timestamp as a local `OffsetDateTime` (config timezone).
fn local_datetime(ms: i64) -> Option<time::OffsetDateTime> {
    let secs = ms.div_euclid(1000);
    time::OffsetDateTime::from_unix_timestamp(secs)
        .ok()
        .map(|t| crate::config::in_zone(t, crate::config::get().tz_offset))
}

/// Calendar-day key (year, day-of-year) for grouping messages into date buckets.
fn day_key(t: time::OffsetDateTime) -> (i32, u16) {
    (t.year(), t.ordinal())
}

/// A day-separator label: "Today" / "Yesterday" / "Wed Jul 2".
fn day_separator_label(t: time::OffsetDateTime, now_local: time::OffsetDateTime) -> String {
    if day_key(t) == day_key(now_local) {
        return "Today".to_string();
    }
    if day_key(t) == day_key(now_local - time::Duration::days(1)) {
        return "Yesterday".to_string();
    }
    format!(
        "{} {} {}",
        weekday_abbr(t.weekday()),
        month_abbr(t.month()),
        t.day()
    )
}

fn weekday_abbr(w: time::Weekday) -> &'static str {
    use time::Weekday::*;
    match w {
        Monday => "Mon",
        Tuesday => "Tue",
        Wednesday => "Wed",
        Thursday => "Thu",
        Friday => "Fri",
        Saturday => "Sat",
        Sunday => "Sun",
    }
}

fn month_abbr(m: time::Month) -> &'static str {
    use time::Month::*;
    match m {
        January => "Jan",
        February => "Feb",
        March => "Mar",
        April => "Apr",
        May => "May",
        June => "Jun",
        July => "Jul",
        August => "Aug",
        September => "Sep",
        October => "Oct",
        November => "Nov",
        December => "Dec",
    }
}

/// Format a ms-epoch timestamp as a compact relative age ("now", "5m", "3h",
/// "2d"), falling back to an absolute date for anything older than a week.
pub(crate) fn format_epoch_millis_relative(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let Ok(t) = time::OffsetDateTime::from_unix_timestamp(secs) else {
        return String::new();
    };
    let elapsed = (time::OffsetDateTime::now_utc() - t).whole_seconds();
    match elapsed {
        e if e < 0 => "now".to_string(),
        e if e < 60 => "now".to_string(),
        e if e < 3_600 => format!("{}m", e / 60),
        e if e < 86_400 => format!("{}h", e / 3_600),
        e if e < 7 * 86_400 => format!("{}d", e / 86_400),
        _ => crate::config::format_list_timestamp(t),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_image_message_shows_its_chip_without_graphics() {
        let mut m = message("m1", "look", 1);
        m.extras.image_url = Some("https://cdn.example/pic.png".into());
        let s = open_with_messages(vec![m], None);
        let joined = screen_text(&s, 60, 14);
        assert!(
            joined.contains("[image]"),
            "a terminal without graphics keeps the chip it always had:\n{joined}",
        );
    }

    #[test]
    fn a_conversation_image_is_fetched_once_and_only_for_the_open_thread() {
        let mut m = message("m1", "look", 1);
        m.extras.image_url = Some("https://cdn.example/pic.png".into());
        let s = open_with_messages(vec![m], None);
        assert_eq!(
            s.image_urls_to_fetch("c1", 8),
            vec!["https://cdn.example/pic.png".to_string()],
        );
        assert!(
            s.image_urls_to_fetch("c1", 8).is_empty(),
            "handing the same URL out twice would re-fetch it on every message",
        );
        assert!(s.image_urls_to_fetch("other", 8).is_empty());
    }

    #[test]
    fn a_mistyped_command_is_refused_in_a_conversation_too() {
        // The same server behavior as cIRC: an unrecognized command is posted
        // as literal text rather than rejected, so the client has to refuse it.
        let mut s = open_with_messages(vec![], None);
        s.handle_key(key(KeyCode::Char('c')));
        for c in "/dcie 2d6".chars() {
            s.handle_key(key(KeyCode::Char(c)));
        }
        let intent = s.handle_key(key(KeyCode::Enter));
        assert!(
            matches!(&intent, CmailIntent::Warn(msg) if msg.contains("/dcie")),
            "expected a warning naming the command, got {intent:?}",
        );
    }

    #[test]
    fn a_circ_only_command_is_refused_in_a_conversation() {
        // The `/mute` family and `/localtime` are cIRC-only per the spec and
        // are a 400 here, so there is no reason to send them.
        let mut s = open_with_messages(vec![], None);
        s.handle_key(key(KeyCode::Char('c')));
        for c in "/mute someone".chars() {
            s.handle_key(key(KeyCode::Char(c)));
        }
        assert!(matches!(
            s.handle_key(key(KeyCode::Enter)),
            CmailIntent::Warn(_)
        ));
    }

    #[test]
    fn a_real_command_still_sends_in_a_conversation() {
        let mut s = open_with_messages(vec![], None);
        s.handle_key(key(KeyCode::Char('c')));
        for c in "/me waves".chars() {
            s.handle_key(key(KeyCode::Char(c)));
        }
        assert!(matches!(
            s.handle_key(key(KeyCode::Enter)),
            CmailIntent::SendMessage { .. }
        ));
    }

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

    fn user(username: &str) -> cs_api::CmailUser {
        cs_api::CmailUser {
            user_id: format!("uid-{username}"),
            username: username.into(),
            display_name: None,
            profile_picture_url: None,
            deleted: false,
        }
    }

    fn convo(id: &str, username: &str) -> CmailConversation {
        CmailConversation {
            conversation_id: id.into(),
            other_user: user(username),
            last_message: None,
            last_message_at: None,
            unread_count: 0,
        }
    }

    fn message(id: &str, content: &str, timestamp: i64) -> CmailMessage {
        CmailMessage {
            id: id.into(),
            sender_id: "uid-alice".into(),
            sender_username: "alice".into(),
            content: content.into(),
            timestamp,
            extras: cs_api::MessageExtras::default(),
        }
    }

    /// A message from the other participant carrying v0.8.4 extras.
    fn message_with(
        id: &str,
        content: &str,
        timestamp: i64,
        extras: cs_api::MessageExtras,
    ) -> CmailMessage {
        CmailMessage {
            extras,
            ..message(id, content, timestamp)
        }
    }

    /// A `dm_presence` entry as the RTDB decoder hands it over.
    fn presence(user_id: &str, username: &str, typing: bool, timestamp: i64) -> CmailPresence {
        CmailPresence {
            user_id: user_id.into(),
            username: username.into(),
            typing,
            timestamp,
        }
    }

    /// The named text style, in the single-name wire shape.
    fn styled(name: &str) -> cs_api::MessageExtras {
        cs_api::MessageExtras {
            style: Some(cs_api::MessageStyle::One(name.into())),
            ..cs_api::MessageExtras::default()
        }
    }

    /// Render `s` into a `width` x `height` backend and return every cell
    /// symbol, row by row, as one string (escape sequences included).
    fn screen_text(s: &CmailScreen, width: u16, height: u16) -> String {
        let theme = Theme::cyber();
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|f| s.render(f, f.area(), &theme, None))
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn new_starts_loading_conversations() {
        let s = CmailScreen::new();
        assert!(s.conversations.loading);
        assert!(matches!(s.mode, CmailMode::Conversations));
    }

    #[test]
    fn n_starts_username_prompt_and_enter_submits() {
        let mut s = CmailScreen::new();
        s.apply_conversations(Ok(vec![]));
        assert_eq!(s.handle_key(key(KeyCode::Char('n'))), CmailIntent::StartNew);
        assert!(s.is_text_input());
        s.handle_key(key(KeyCode::Char('a')));
        s.handle_key(key(KeyCode::Char('l')));
        assert_eq!(
            s.handle_key(key(KeyCode::Enter)),
            CmailIntent::SubmitNew {
                username: "al".into()
            }
        );
    }

    #[test]
    fn slash_filters_the_conversation_list_and_enter_opens_a_match() {
        let mut s = CmailScreen::new();
        s.apply_conversations(Ok(vec![
            convo("c1", "alice"),
            convo("c2", "bob"),
            convo("c3", "carol"),
        ]));
        // `/` opens the filter; typing narrows to matches.
        assert_eq!(s.handle_key(key(KeyCode::Char('/'))), CmailIntent::None);
        assert!(s.is_filtering());
        assert!(s.is_text_input());
        s.handle_key(key(KeyCode::Char('b')));
        assert_eq!(s.conversation_view(), vec![1]); // only "bob"
                                                    // Enter opens the single match, regardless of the raw item index.
        assert_eq!(
            s.handle_key(key(KeyCode::Enter)),
            CmailIntent::OpenConversation {
                conversation_id: "c2".into()
            }
        );
    }

    #[test]
    fn esc_closes_the_conversation_filter_before_leaving() {
        let mut s = CmailScreen::new();
        s.apply_conversations(Ok(vec![convo("c1", "alice")]));
        s.handle_key(key(KeyCode::Char('/')));
        s.handle_key(key(KeyCode::Char('z'))); // no matches
        assert!(s.is_filtering());
        // Esc (via the app's handle_escape) clears the filter and stays put.
        assert_eq!(s.handle_escape(), Some(CmailIntent::None));
        assert!(!s.is_filtering());
        // A second Esc now falls through (None → app opens the menu).
        assert_eq!(s.handle_escape(), None);
    }

    #[test]
    fn enter_opens_selected_conversation() {
        let mut s = CmailScreen::new();
        s.apply_conversations(Ok(vec![convo("c1", "alice")]));
        assert_eq!(
            s.handle_key(key(KeyCode::Enter)),
            CmailIntent::OpenConversation {
                conversation_id: "c1".into()
            }
        );
    }

    #[test]
    fn esc_from_open_conversation_returns_to_conversation_list() {
        let mut s = CmailScreen::new();
        let c = convo("c1", "alice");
        s.mode = CmailMode::Conversation {
            conversation: c,
            messages: TabState::default(),
        };
        assert_eq!(
            s.handle_key(key(KeyCode::Esc)),
            CmailIntent::BackToConversations
        );
        assert!(matches!(s.mode, CmailMode::Conversations));
    }

    #[test]
    fn esc_from_new_conversation_input_cancels_without_opening_global_menu() {
        let mut s = CmailScreen::new();
        s.mode = CmailMode::Starting {
            username: "alice".into(),
        };
        assert_eq!(s.handle_key(key(KeyCode::Esc)), CmailIntent::CancelInput);
        assert!(matches!(s.mode, CmailMode::Conversations));
    }

    fn ctrl(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            state: KeyEventState::empty(),
        }
    }

    #[test]
    fn the_same_older_page_twice_is_not_held_twice() {
        let mut messages: TabState<CmailMessage> = TabState::loading();
        messages.apply_initial(Ok((vec![message("m3", "newest", 3_000)], None)));
        let page = || {
            Ok((
                vec![
                    message("m1", "oldest", 1_000),
                    message("m2", "older", 2_000),
                ],
                Some("1000".to_string()),
            ))
        };
        apply_older_messages(&mut messages, page());
        apply_older_messages(&mut messages, page());
        let ids: Vec<&str> = messages.items.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["m1", "m2", "m3"]);
    }

    fn open_with_messages(msgs: Vec<CmailMessage>, cursor: Option<String>) -> CmailScreen {
        let mut s = CmailScreen::new();
        s.apply_conversations(Ok(vec![convo("c1", "alice")]));
        s.open_conversation("c1");
        s.apply_messages("c1", true, Ok((msgs, cursor)));
        s
    }

    /// The same fixture as `open_with_messages`, with the correspondent's
    /// account deleted (v0.8.10 § List Conversations).
    fn open_with_deleted_correspondent() -> CmailScreen {
        let mut s = CmailScreen::new();
        let mut c = convo("c1", "ghost");
        c.other_user.deleted = true;
        s.apply_conversations(Ok(vec![c]));
        s.open_conversation("c1");
        s.apply_messages("c1", true, Ok((Vec::new(), None)));
        s
    }

    #[test]
    fn a_thread_with_a_deleted_account_is_marked_but_not_restricted() {
        // v0.8.10 § List Conversations gives `otherUser.deleted` and says
        // nothing about what it does to sending; the only documented refusal on
        // a send is a block, which answers 403. This client used to refuse the
        // send itself, which invented a rule the API does not state — and the
        // house convention everywhere else (editing, supporter features) is to
        // send the request and let the server's answer surface.
        let mut s = open_with_deleted_correspondent();
        assert_eq!(s.open_conversation_id(), Some("c1"));

        s.handle_key(key(KeyCode::Char('c')));
        for c in "yo".chars() {
            s.handle_key(key(KeyCode::Char(c)));
        }
        assert_eq!(
            s.handle_key(key(KeyCode::Enter)),
            CmailIntent::SendMessage {
                conversation_id: "c1".into(),
                content: "yo".into(),
            },
            "the send goes out; the server decides"
        );
    }

    #[test]
    fn a_deleted_account_is_still_labelled_in_the_conversation_list() {
        // The marking half is what the spec does document, and it stays.
        let mut s = CmailScreen::new();
        let mut c = convo("c1", "ghost");
        c.other_user.deleted = true;
        s.apply_conversations(Ok(vec![c]));
        assert!(s.conversations.items[0].other_user.deleted);
    }

    #[test]
    fn a_live_correspondent_is_unaffected_by_the_deleted_check() {
        let mut s = open_with_messages(vec![], None);
        s.handle_key(key(KeyCode::Char('c')));
        for c in "yo".chars() {
            s.handle_key(key(KeyCode::Char(c)));
        }
        assert_eq!(
            s.handle_key(key(KeyCode::Enter)),
            CmailIntent::SendMessage {
                conversation_id: "c1".into(),
                content: "yo".into(),
            }
        );
    }

    #[test]
    fn c_focuses_the_inline_composer_and_ctrl_e_expands_to_the_editor() {
        let mut s = open_with_messages(vec![], None);
        // `c` focuses the inline composer (captures text) without opening the editor.
        assert_eq!(s.handle_key(key(KeyCode::Char('c'))), CmailIntent::None);
        assert!(s.is_text_input());
        s.handle_key(key(KeyCode::Char('h')));
        s.handle_key(key(KeyCode::Char('i')));
        // Ctrl+E expands into the full editor, carrying the draft.
        assert_eq!(
            s.handle_key(ctrl(KeyCode::Char('e'))),
            CmailIntent::StartCompose {
                conversation_id: "c1".into(),
                draft: "hi".into(),
            }
        );
    }

    #[test]
    fn typing_a_message_and_pressing_enter_sends_optimistically() {
        let mut s = open_with_messages(vec![], None);
        s.handle_key(key(KeyCode::Char('c'))); // focus composer
        for c in "yo".chars() {
            s.handle_key(key(KeyCode::Char(c)));
        }
        assert_eq!(
            s.handle_key(key(KeyCode::Enter)),
            CmailIntent::SendMessage {
                conversation_id: "c1".into(),
                content: "yo".into(),
            }
        );
        // The draft clears and the message shows immediately as pending.
        assert_eq!(s.outgoing.len(), 1);
        assert_eq!(s.outgoing[0].content, "yo");
        assert!(!s.outgoing[0].failed);
    }

    #[test]
    fn a_failed_send_marks_the_outgoing_and_ctrl_r_retries_it() {
        let mut s = open_with_messages(vec![], None);
        s.handle_key(key(KeyCode::Char('c')));
        for c in "yo".chars() {
            s.handle_key(key(KeyCode::Char(c)));
        }
        s.handle_key(key(KeyCode::Enter));
        // Server rejects it.
        assert!(!s.finish_send("c1", "yo", Err("boom".into())));
        assert!(s.outgoing[0].failed);
        // Ctrl+R re-sends the failed message and clears its failed flag.
        assert_eq!(
            s.handle_key(ctrl(KeyCode::Char('r'))),
            CmailIntent::RetryFailed {
                conversation_id: "c1".into(),
                contents: vec!["yo".into()],
            }
        );
        assert!(!s.outgoing[0].failed);
    }

    #[test]
    fn opening_conversation_selects_newest_message() {
        let mut s = CmailScreen::new();
        s.apply_conversations(Ok(vec![convo("c1", "alice")]));
        s.open_conversation("c1");

        s.apply_messages(
            "c1",
            true,
            Ok((
                vec![
                    message("m1", "oldest", 1_000),
                    message("m2", "middle", 2_000),
                    message("m3", "newest", 3_000),
                ],
                Some("1000".into()),
            )),
        );

        let CmailMode::Conversation { messages, .. } = &s.mode else {
            panic!("conversation should remain open");
        };
        assert_eq!(messages.selected, 2);
        assert_eq!(messages.items[messages.selected].content, "newest");
    }

    #[test]
    fn short_conversation_renders_messages_at_bottom() {
        let mut s = CmailScreen::new();
        s.apply_conversations(Ok(vec![convo("c1", "alice")]));
        s.open_conversation("c1");
        s.apply_messages(
            "c1",
            true,
            Ok((
                vec![
                    message("m1", "oldest-visible", 1_000),
                    message("m2", "newest-visible", 2_000),
                ],
                None,
            )),
        );

        let theme = Theme::cyber();
        let backend = ratatui::backend::TestBackend::new(60, 12);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|f| s.render(f, f.area(), &theme, None))
            .unwrap();

        let buffer = terminal.backend().buffer();
        let row_text = |y| -> String {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect()
        };
        let rows = (0..buffer.area.height)
            .map(|y| format!("{y}: {}", row_text(y)))
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            !row_text(1).contains("oldest-visible"),
            "message list should not start at the top when it can sit at the bottom"
        );
        // Sender headers now show the display name (username when unset), no "@".
        assert!(row_text(6).contains("alice"), "{rows}");
        assert!(row_text(7).contains("oldest-visible"), "{rows}");
        assert!(row_text(8).contains("alice"), "{rows}");
        assert!(row_text(9).contains("newest-visible"), "{rows}");
    }

    #[test]
    fn conversation_shows_day_separator_and_unread_divider() {
        let mut s = CmailScreen::new();
        // unread_count on the conversation (v0.8.4 has no per-message read) drives
        // the "new" divider; the first message also gets a day separator.
        let mut c = convo("c1", "alice");
        c.unread_count = 1;
        s.apply_conversations(Ok(vec![c]));
        s.open_conversation("c1");
        // A message from alice (the other participant), so it counts as unread.
        s.apply_messages(
            "c1",
            true,
            Ok((vec![message("m1", "hello there", 1_000)], None)),
        );

        let theme = Theme::cyber();
        let backend = ratatui::backend::TestBackend::new(60, 12);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|f| s.render(f, f.area(), &theme, None))
            .unwrap();

        let buffer = terminal.backend().buffer();
        let text: String = (0..buffer.area.height)
            .flat_map(|y| (0..buffer.area.width).map(move |x| (x, y)))
            .map(|(x, y)| buffer[(x, y)].symbol())
            .collect();
        assert!(
            text.contains("── new ──"),
            "unread divider missing:\n{text}"
        );
        assert!(
            text.contains("hello there"),
            "message body missing:\n{text}"
        );
    }

    #[test]
    fn scrolling_up_from_oldest_loads_older_and_prepends_without_jumping() {
        let mut s = CmailScreen::new();
        s.apply_conversations(Ok(vec![convo("c1", "alice")]));
        s.open_conversation("c1");
        s.apply_messages(
            "c1",
            true,
            Ok((
                vec![
                    message("m2", "current-oldest", 2_000),
                    message("m3", "newest", 3_000),
                ],
                Some("2000".into()),
            )),
        );

        if let CmailMode::Conversation { messages, .. } = &mut s.mode {
            messages.selected = 0;
        }
        assert_eq!(
            s.handle_key(key(KeyCode::Up)),
            CmailIntent::LoadOlder {
                conversation_id: "c1".into(),
                before: Some(2_000),
            }
        );

        s.apply_messages(
            "c1",
            false,
            Ok((vec![message("m1", "prepended-older", 1_000)], None)),
        );

        let CmailMode::Conversation { messages, .. } = &s.mode else {
            panic!("conversation should remain open");
        };
        assert_eq!(
            messages
                .items
                .iter()
                .map(|m| m.content.as_str())
                .collect::<Vec<_>>(),
            vec!["prepended-older", "current-oldest", "newest"]
        );
        assert_eq!(messages.selected, 1);
        assert_eq!(messages.items[messages.selected].content, "current-oldest");
    }

    #[test]
    fn editor_text_returns_to_the_composer_for_a_final_review() {
        // The full editor is an expanded surface: its text comes back to the
        // inline draft (focused), and Enter there sends it.
        let mut s = open_with_messages(vec![], None);
        s.set_draft_and_focus("expanded message".into());
        assert!(s.is_text_input());
        assert_eq!(
            s.handle_key(key(KeyCode::Enter)),
            CmailIntent::SendMessage {
                conversation_id: "c1".into(),
                content: "expanded message".into(),
            }
        );
    }

    #[test]
    fn reload_after_send_replaces_the_list_instead_of_prepending_it() {
        // Regression: a post-send reload uses `before = None`, i.e. it re-fetches
        // the newest page. It must replace the thread, not be mistaken for an
        // older-page prepend (which duplicated and mis-ordered every message).
        let mut s = open_with_messages(
            vec![
                message("m1", "first", 1_000),
                message("m2", "second", 2_000),
            ],
            Some("1000".into()),
        );

        // Send "third" inline (optimistic), then the server confirms it.
        s.handle_key(key(KeyCode::Char('c')));
        for c in "third".chars() {
            s.handle_key(key(KeyCode::Char(c)));
        }
        s.handle_key(key(KeyCode::Enter));
        assert!(s.finish_send("c1", "third", Ok(())));
        assert!(
            s.outgoing.is_empty(),
            "confirmed send clears the optimistic entry"
        );

        // The reload (before = None → initial) returns the newest page, now
        // including the just-sent message.
        s.apply_messages(
            "c1",
            true,
            Ok((
                vec![
                    message("m1", "first", 1_000),
                    message("m2", "second", 2_000),
                    message("m3", "third", 3_000),
                ],
                Some("1000".into()),
            )),
        );

        let CmailMode::Conversation { messages, .. } = &s.mode else {
            panic!("conversation should remain open after send");
        };
        assert_eq!(
            messages
                .items
                .iter()
                .map(|m| m.content.as_str())
                .collect::<Vec<_>>(),
            vec!["first", "second", "third"],
            "reload must replace, not prepend-and-duplicate"
        );
        assert_eq!(messages.selected, 2);
        assert_eq!(messages.items[messages.selected].content, "third");
    }

    #[test]
    fn apply_live_dedupes_and_follows_the_tail_when_pinned_to_bottom() {
        let mut s = CmailScreen::new();
        s.apply_conversations(Ok(vec![convo("c1", "alice")]));
        s.open_conversation("c1");
        s.apply_messages("c1", true, Ok((vec![message("m1", "hi", 1_000)], None)));

        // The live stream's opening window re-delivers m1 and adds a new m2.
        s.apply_live(
            "c1",
            vec![message("m1", "hi", 1_000), message("m2", "reply", 2_000)],
        );

        let CmailMode::Conversation { messages, .. } = &s.mode else {
            panic!("conversation should remain open");
        };
        assert_eq!(messages.items.len(), 2, "duplicate m1 must be de-duped");
        assert_eq!(messages.items[1].content, "reply");
        assert_eq!(
            messages.selected, 1,
            "the view follows the new tail when it was pinned to the bottom"
        );
    }

    #[test]
    fn the_typing_indicator_shows_only_while_the_flag_is_fresh() {
        // § Typing Indicator: typing counts only while the flag is set *and*
        // the entry is newer than staleAfterMs, and a flag going stale produces
        // no event, so the answer has to be re-derived against the clock.
        let mut s = open_with_messages(vec![], None);
        s.set_typing_stale_after("c1", Duration::from_secs(9));
        s.apply_typing_presence(
            "c1",
            vec![CmailPresenceUpdate::Full(presence(
                "uid-alice",
                "alice",
                true,
                100_000,
            ))],
        );
        assert_eq!(
            s.typing_label(101_000).as_deref(),
            Some("alice is typing…"),
            "a second-old flag is live"
        );
        assert_eq!(
            s.typing_label(109_000),
            None,
            "the same entry is stale nine seconds on, with no event to say so"
        );
    }

    #[test]
    fn the_typing_indicator_ignores_your_own_presence_entry() {
        // Both participants publish to the same node, so the local user's own
        // flag must never come back as "…is typing".
        let mut s = open_with_messages(vec![], None);
        s.apply_typing_presence(
            "c1",
            vec![CmailPresenceUpdate::Full(presence(
                "uid-me", "me", true, 100_000,
            ))],
        );
        assert_eq!(s.typing_label(100_500), None);
    }

    #[test]
    fn a_presence_patch_keeps_the_indicator_up_between_heartbeats() {
        let mut s = open_with_messages(vec![], None);
        s.set_typing_stale_after("c1", Duration::from_secs(9));
        s.apply_typing_presence(
            "c1",
            vec![CmailPresenceUpdate::Full(presence(
                "uid-alice",
                "alice",
                true,
                100_000,
            ))],
        );
        // A heartbeat moves only the timestamp: merged in, it must not blank the
        // username or clear the flag beside it.
        s.apply_typing_presence(
            "c1",
            vec![CmailPresenceUpdate::Partial {
                user_id: "uid-alice".into(),
                patch: cs_api::CmailPresencePatch {
                    timestamp: Some(108_000),
                    ..cs_api::CmailPresencePatch::default()
                },
            }],
        );
        assert_eq!(
            s.typing_label(109_000).as_deref(),
            Some("alice is typing…"),
            "the refreshed entry is live again"
        );

        // A fragment for someone with no held entry is not an entry.
        let mut fresh = open_with_messages(vec![], None);
        fresh.apply_typing_presence(
            "c1",
            vec![CmailPresenceUpdate::Partial {
                user_id: "uid-alice".into(),
                patch: cs_api::CmailPresencePatch {
                    typing: Some(true),
                    timestamp: Some(100_000),
                    ..cs_api::CmailPresencePatch::default()
                },
            }],
        );
        assert_eq!(fresh.typing_label(100_500), None);

        // One that names the person is their entry arriving as a patch.
        fresh.apply_typing_presence(
            "c1",
            vec![CmailPresenceUpdate::Partial {
                user_id: "uid-alice".into(),
                patch: cs_api::CmailPresencePatch {
                    username: Some("alice".into()),
                    typing: Some(true),
                    timestamp: Some(100_000),
                },
            }],
        );
        assert_eq!(
            fresh.typing_label(100_500).as_deref(),
            Some("alice is typing…")
        );
    }

    #[test]
    fn clearing_the_flag_takes_the_indicator_down_at_once() {
        let mut s = open_with_messages(vec![], None);
        s.apply_typing_presence(
            "c1",
            vec![CmailPresenceUpdate::Full(presence(
                "uid-alice",
                "alice",
                true,
                100_000,
            ))],
        );
        assert!(s.typing_label(100_500).is_some());
        // `DELETE .../typing` removes the node rather than letting it age out.
        s.apply_typing_presence(
            "c1",
            vec![CmailPresenceUpdate::Removed {
                user_id: "uid-alice".into(),
            }],
        );
        assert_eq!(s.typing_label(100_500), None);
    }

    #[test]
    fn a_polled_typing_status_raises_and_lowers_the_indicator() {
        let mut s = open_with_messages(vec![], None);
        s.apply_typing_status(
            "c1",
            &CmailTypingStatus {
                conversation_id: "c1".into(),
                user_id: "uid-alice".into(),
                username: "alice".into(),
                typing: true,
                // Started composing long ago: the answer is still "typing now",
                // so `since` must not be mistaken for a refresh time.
                since: Some(1_000),
                stale_after_ms: 9_000,
            },
        );
        assert_eq!(
            s.typing_label(now_epoch_millis()).as_deref(),
            Some("alice is typing…")
        );

        s.apply_typing_status(
            "c1",
            &CmailTypingStatus {
                conversation_id: "c1".into(),
                ..CmailTypingStatus::default()
            },
        );
        assert_eq!(s.typing_label(now_epoch_millis()), None);
    }

    #[test]
    fn typing_updates_for_another_conversation_are_ignored() {
        let mut s = open_with_messages(vec![], None);
        s.apply_typing_presence(
            "c2",
            vec![CmailPresenceUpdate::Full(presence(
                "uid-alice",
                "alice",
                true,
                100_000,
            ))],
        );
        assert_eq!(s.typing_label(100_500), None);
    }

    #[test]
    fn the_typing_indicator_renders_between_the_thread_and_the_composer() {
        let mut s = open_with_messages(vec![message("m1", "hello there", 1_000)], None);
        assert!(
            !screen_text(&s, 60, 12).contains("is typing"),
            "an idle thread claims no row for it"
        );
        s.apply_typing_presence(
            "c1",
            vec![CmailPresenceUpdate::Full(presence(
                "uid-alice",
                "alice",
                true,
                now_epoch_millis(),
            ))],
        );
        let text = screen_text(&s, 60, 12);
        assert!(text.contains("alice is typing…"), "{text}");
    }

    #[test]
    fn typing_in_the_composer_signals_the_shell_and_going_idle_clears_it() {
        let mut s = open_with_messages(vec![], None);
        s.handle_key(key(KeyCode::Char('c'))); // focus the composer
        assert_eq!(
            s.handle_key(key(KeyCode::Char('y'))),
            CmailIntent::TypingActive {
                conversation_id: "c1".into()
            }
        );
        assert_eq!(s.typing_conversation(), Some("c1"));
        // Backspacing the draft away is the input going idle.
        assert_eq!(
            s.handle_key(key(KeyCode::Backspace)),
            CmailIntent::TypingIdle {
                conversation_id: "c1".into()
            }
        );
        assert_eq!(s.typing_conversation(), None);
    }

    #[test]
    fn unfocusing_the_composer_reports_the_input_idle_and_keeps_the_draft() {
        let mut s = open_with_messages(vec![], None);
        s.handle_key(key(KeyCode::Char('c')));
        s.handle_key(key(KeyCode::Char('h')));
        assert_eq!(
            s.handle_key(key(KeyCode::Esc)),
            CmailIntent::TypingIdle {
                conversation_id: "c1".into()
            }
        );
        assert!(!s.is_text_input(), "the composer lost focus");
        assert_eq!(s.draft_for_test(), "h", "but the draft survives");
        assert_eq!(s.typing_conversation(), None);
    }

    #[test]
    fn a_pasted_or_edited_draft_still_counts_as_typing() {
        // Neither path goes through `handle_key`, so the shell asks instead of
        // waiting for an intent that will never come.
        let mut s = open_with_messages(vec![], None);
        s.handle_key(key(KeyCode::Char('c')));
        s.paste_text("pasted body");
        assert_eq!(s.typing_conversation(), Some("c1"));

        let mut edited = open_with_messages(vec![], None);
        edited.set_draft_and_focus("from the editor".into());
        assert_eq!(edited.typing_conversation(), Some("c1"));
    }

    #[test]
    fn opening_another_conversation_drops_the_previous_typing_state() {
        let mut s = CmailScreen::new();
        s.apply_conversations(Ok(vec![convo("c1", "alice"), convo("c2", "bob")]));
        s.open_conversation("c1");
        s.apply_typing_presence(
            "c1",
            vec![CmailPresenceUpdate::Full(presence(
                "uid-alice",
                "alice",
                true,
                now_epoch_millis(),
            ))],
        );
        assert!(s.typing_label(now_epoch_millis()).is_some());
        s.open_conversation("c2");
        assert_eq!(s.typing_label(now_epoch_millis()), None);
    }

    /// Renders `s` into a fixed backend and returns the inner (border-stripped)
    /// text rows, trailing-trimmed.
    fn render_rows(s: &CmailScreen, width: u16, height: u16) -> Vec<String> {
        let theme = Theme::cyber();
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|f| s.render(f, f.area(), &theme, None))
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    // Strip the left/right border cells before trimming.
                    .trim_matches(|c| c == '│' || c == '┌' || c == '┐' || c == '└' || c == '┘')
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    /// Focus the composer and type `text` into it.
    fn composed(s: &mut CmailScreen, text: &str) {
        s.handle_key(key(KeyCode::Char('c')));
        for c in text.chars() {
            s.handle_key(key(KeyCode::Char(c)));
        }
    }

    /// The composer's rendered rows with the prompt gutter stripped, joined back
    /// into the draft text they show. The caret is a reverse-video cell, so it
    /// contributes the character underneath it (or a blank at end of text).
    fn composer_text(s: &CmailScreen, width: u16, height: u16) -> String {
        let rows = render_rows(s, width, height);
        let first = rows
            .iter()
            .position(|r| r.starts_with('›') || r.starts_with('…'))
            .expect("composer should be visible");
        let hint = rows
            .iter()
            .position(|r| r.contains("enter send"))
            .expect("composer hint row should be visible");
        rows[first..hint]
            .iter()
            .map(|r| r.chars().skip(composer::PROMPT.chars().count()).collect())
            .collect::<Vec<String>>()
            .join("")
    }

    /// A draft of `n` letters, with no spaces to wrap on, so every character has
    /// to be accounted for in the rows that come back.
    fn long_draft(n: usize) -> String {
        (0..n).map(|i| char::from(b'a' + (i % 26) as u8)).collect()
    }

    /// A thread of mixed heights: every fifth message wraps onto four rows,
    /// which is what leaves a whole-message viewport with rows over.
    fn mixed_heights(n: i64) -> CmailScreen {
        let msgs: Vec<CmailMessage> = (0..n)
            .map(|i| {
                let body = if i % 5 == 0 {
                    format!("long {} {}", i, "word ".repeat(20))
                } else {
                    format!("line {i}")
                };
                message(&format!("m{i}"), &body, 1_000 + i)
            })
            .collect();
        open_with_messages(msgs, None)
    }

    /// The rows between the title and the footer, as drawn.
    fn pane_rows(rows: &[String]) -> &[String] {
        let footer = rows
            .iter()
            .position(|r| {
                r.starts_with('\u{203a}') || r.starts_with('\u{2026}') || r.contains("c compose")
            })
            .expect("the footer should be on screen");
        &rows[1..footer]
    }

    #[test]
    fn a_thread_leaves_no_blank_band_under_its_title_at_any_height() {
        // Regression: the pane tiled whole messages and blanked the rows the
        // next message up didn't fit in. How many that was fell out of the pane
        // height and the message heights alone, so nothing the reader could do
        // closed the band — a terminal resized to an awkward height left a gap
        // under the thread title that survived scrolling, leaving the thread,
        // and restarting the client.
        for height in 12..=30u16 {
            let s = mixed_heights(40);
            let rows = render_rows(&s, 50, height);
            let pane = pane_rows(&rows);
            assert!(
                !pane.is_empty() && !pane.iter().any(|r| r.trim().is_empty()),
                "height {height} left the thread pane holed:\n{}",
                rows.join("\n"),
            );
        }
    }

    #[test]
    fn the_message_straddling_the_top_edge_is_drawn_short_not_dropped() {
        // The pane scrolls by row, so the message the top edge lands in keeps
        // the rows that fit rather than being left out whole.
        let s = mixed_heights(40);
        let rows = render_rows(&s, 50, 14);
        let pane = pane_rows(&rows);
        // The top edge lands inside message 35, which keeps the rows that fit
        // and loses its speaker row off the top rather than being left out.
        assert!(
            pane[0].contains("long 35") && !pane[0].contains('\u{b7}'),
            "the top message should be drawn short, its speaker row cut off:\n{}",
            rows.join("\n"),
        );
        assert!(
            pane.last().is_some_and(|r| r.contains("line 39")),
            "the newest message still sits flush above the composer:\n{}",
            rows.join("\n"),
        );
    }

    #[test]
    fn scrolling_back_fills_the_thread_pane_too() {
        // The blank band used to be taken off the *top* whatever the reader was
        // looking at, so scrolling back showed fewer messages than fitted and
        // still carried the gap.
        for height in 12..=30u16 {
            let mut s = mixed_heights(40);
            let _ = render_rows(&s, 50, height);
            for _ in 0..6 {
                s.handle_key(key(KeyCode::Up));
            }
            let rows = render_rows(&s, 50, height);
            let pane = pane_rows(&rows);
            assert!(
                !pane.iter().any(|r| r.trim().is_empty()),
                "height {height} left a scrolled-back thread holed:\n{}",
                rows.join("\n"),
            );
        }
    }

    #[test]
    fn a_long_draft_wraps_onto_more_composer_rows() {
        // Regression: the composer drew a single line, so everything past the
        // right edge of the pane simply fell off the screen as it was typed.
        // cIRC's composer soft-wraps; this is the same field, so it must too.
        let mut s = open_with_messages(vec![], None);
        let draft = long_draft(120);
        composed(&mut s, &draft);

        let rows = render_rows(&s, 50, 16);
        let first = rows
            .iter()
            .position(|r| r.starts_with('›'))
            .expect("composer should be visible");
        let hint = rows
            .iter()
            .position(|r| r.contains("enter send"))
            .expect("composer hint row should be visible");
        assert!(
            hint - first > 1,
            "a draft wider than the pane must wrap onto further rows:\n{}",
            rows.join("\n"),
        );
        assert_eq!(
            composer_text(&s, 50, 16),
            draft,
            "every character typed stays on screen"
        );
    }

    #[test]
    fn an_overlong_draft_scrolls_the_composer_and_keeps_the_tail_in_view() {
        let mut s = open_with_messages(vec![], None);
        let draft = long_draft(400);
        composed(&mut s, &draft);

        let rows = render_rows(&s, 50, 20);
        let first = rows
            .iter()
            .position(|r| r.starts_with('…'))
            .expect("a scrolled composer marks the rows above it");
        let hint = rows
            .iter()
            .position(|r| r.contains("enter send"))
            .expect("composer hint row should be visible");
        assert_eq!(
            (hint - first) as u16,
            composer::MAX_ROWS,
            "the composer stops growing and scrolls instead:\n{}",
            rows.join("\n"),
        );
        let shown = composer_text(&s, 50, 20);
        assert!(
            draft.ends_with(shown.trim_end()),
            "typing shows the tail of the draft, where the caret is:\n{shown}"
        );
    }

    #[test]
    fn the_composer_never_crowds_the_conversation_out() {
        let mut s = open_with_messages(vec![message("m1", "hi", 1_000)], None);
        composed(&mut s, &long_draft(400));

        // A short terminal: the draft would happily take every row it can get.
        let rows = render_rows(&s, 50, 10);
        let first = rows
            .iter()
            .position(|r| r.starts_with('›') || r.starts_with('…'))
            .expect("composer should be visible");
        assert!(
            first >= usize::from(composer::MIN_CHAT_ROWS),
            "the conversation keeps its rows however long the draft is:\n{}",
            rows.join("\n"),
        );
        assert!(
            rows.iter().any(|r| r.contains("hi")),
            "the message pane is still drawn:\n{}",
            rows.join("\n"),
        );
    }

    #[test]
    fn a_long_message_wraps_instead_of_being_clipped() {
        // Regression: the thread hard-coded two rows per message and never
        // wrapped the body, so everything past the pane width was lost.
        let long = "the quick brown fox jumps over the lazy dog and keeps on running";
        let s = open_with_messages(vec![message("m1", long, 1_000)], None);
        let text = screen_text(&s, 40, 12);
        assert!(text.contains("the quick brown"), "{text}");
        assert!(
            text.contains("keeps on running"),
            "the tail must wrap onto another row: {text}"
        );
    }

    #[test]
    fn message_heights_follow_the_body_that_is_drawn() {
        let plain = message("m1", "hello", 1_000);
        let captioned = message_with(
            "m2",
            "look at this",
            2_000,
            cs_api::MessageExtras {
                image_url: Some("https://cdn.example/pic.png".into()),
                ..cs_api::MessageExtras::default()
            },
        );
        let heights = message_row_heights(
            &[plain, captioned],
            Some(1),
            chat::BodyLayout::new(40),
            &|_| None,
        );
        assert_eq!(
            heights,
            vec![2 + 1, 3 + 1],
            "day separator + header + body, then the unread divider + header + caption + chip",
        );
    }

    #[test]
    fn an_attachment_renders_as_a_chip_carrying_its_link() {
        let s = open_with_messages(
            vec![message_with(
                "m1",
                "",
                1_000,
                cs_api::MessageExtras {
                    image_url: Some("https://cdn.example/pic.png".into()),
                    ..cs_api::MessageExtras::default()
                },
            )],
            None,
        );
        let text = screen_text(&s, 60, 12);
        assert!(text.contains("[image]"), "{text}");
        assert!(
            text.contains("]8;;https://cdn.example/pic.png"),
            "the chip must carry an OSC 8 link: {text}"
        );
    }

    #[test]
    fn an_action_renders_in_the_third_person() {
        let s = open_with_messages(
            vec![message_with(
                "m1",
                "waves",
                1_000,
                cs_api::MessageExtras {
                    is_action: true,
                    ..cs_api::MessageExtras::default()
                },
            )],
            None,
        );
        let text = screen_text(&s, 60, 12);
        assert!(text.contains("* alice waves"), "{text}");
    }

    #[test]
    fn o_plays_a_track_and_otherwise_opens_the_picture() {
        let track = cs_api::AudioAttachment {
            src: "https://youtu.be/dQw4w9WgXcQ".into(),
            origin: "youtube".into(),
            artist: "Art of Noise".into(),
            title: "Paranoimia".into(),
            genre: None,
            cover: None,
        };
        let mut s = open_with_messages(
            vec![message_with(
                "m1",
                "listen to this",
                1_000,
                cs_api::MessageExtras {
                    audio_attachment: Some(track),
                    ..cs_api::MessageExtras::default()
                },
            )],
            None,
        );
        assert_eq!(
            s.handle_key(key(KeyCode::Char('o'))),
            CmailIntent::PlayJukebox(super::super::audio::JukeboxTrack {
                url: "https://youtu.be/dQw4w9WgXcQ".into(),
                artist: "Art of Noise".into(),
                title: "Paranoimia".into(),
            })
        );

        let mut gif = open_with_messages(
            vec![message_with(
                "m1",
                "",
                1_000,
                cs_api::MessageExtras {
                    gif_url: Some("https://cdn.example/a.gif".into()),
                    ..cs_api::MessageExtras::default()
                },
            )],
            None,
        );
        assert_eq!(
            gif.handle_key(key(KeyCode::Char('o'))),
            CmailIntent::OpenUrl("https://cdn.example/a.gif".into())
        );

        // Nothing attached: the key is simply inert.
        let mut plain = open_with_messages(vec![message("m1", "hi", 1_000)], None);
        assert_eq!(plain.handle_key(key(KeyCode::Char('o'))), CmailIntent::None);
    }

    #[test]
    fn v_reveals_a_spoiler_and_hides_it_again() {
        let mut s = open_with_messages(
            vec![message_with(
                "m1",
                "the butler did it",
                1_000,
                styled("spoiler"),
            )],
            None,
        );
        assert!(
            !screen_text(&s, 60, 12).contains("butler"),
            "a spoiler is masked until the reader asks for it"
        );
        assert_eq!(s.handle_key(key(KeyCode::Char('v'))), CmailIntent::None);
        let revealed = screen_text(&s, 60, 12);
        assert!(revealed.contains("the butler did it"), "{revealed}");
        // The same key puts it back.
        s.handle_key(key(KeyCode::Char('v')));
        assert!(!screen_text(&s, 60, 12).contains("butler"));
    }

    #[test]
    fn v_does_nothing_to_a_message_without_a_spoiler() {
        let mut s = open_with_messages(vec![message("m1", "plain text", 1_000)], None);
        assert_eq!(s.handle_key(key(KeyCode::Char('v'))), CmailIntent::None);
        assert!(screen_text(&s, 60, 12).contains("plain text"));
    }

    #[test]
    fn the_browse_footer_offers_only_the_keys_the_selection_can_use() {
        let plain = open_with_messages(vec![message("m1", "hi", 1_000)], None);
        let text = screen_text(&plain, 70, 12);
        assert!(!text.contains("o open"), "{text}");
        assert!(!text.contains("v reveal"), "{text}");

        let spoiler = open_with_messages(
            vec![message_with("m1", "hidden", 1_000, styled("spoiler"))],
            None,
        );
        assert!(screen_text(&spoiler, 70, 12).contains("v reveal"));

        let gif = open_with_messages(
            vec![message_with(
                "m1",
                "",
                1_000,
                cs_api::MessageExtras {
                    gif_url: Some("https://cdn.example/a.gif".into()),
                    ..cs_api::MessageExtras::default()
                },
            )],
            None,
        );
        assert!(screen_text(&gif, 70, 12).contains("o open"));
    }

    #[test]
    fn art_reaches_cmail_with_its_indentation_and_its_canvas() {
        // v0.9.8 § Commands: `/art` is no longer cIRC-only.
        let mut s = open_with_messages(vec![message("m1", "hi", 1_000)], None);
        s.handle_key(key(KeyCode::Char('c')));
        let picture = "/art\n  /\\_/\\\n ( o.o )\n";
        s.draft = picture.to_string();
        assert_eq!(
            s.handle_key(key(KeyCode::Enter)),
            CmailIntent::SendMessage {
                conversation_id: "c1".into(),
                content: "/art\n  /\\_/\\\n ( o.o )".into(),
            },
            "leading spaces are the picture"
        );

        // Taller than ten lines is fine for art, taller than its canvas is not.
        s.handle_key(key(KeyCode::Char('c')));
        s.draft = format!("/art\n{}", "#\n".repeat(12));
        assert!(matches!(
            s.handle_key(key(KeyCode::Enter)),
            CmailIntent::SendMessage { .. }
        ));
        s.handle_key(key(KeyCode::Char('c')));
        s.draft = format!("/art\n{}", "#\n".repeat(30));
        assert!(matches!(
            s.handle_key(key(KeyCode::Enter)),
            CmailIntent::Warn(w) if w.contains("art too tall")
        ));
    }

    #[test]
    fn a_help_reply_joins_the_thread_and_every_line_can_be_reached() {
        // § Commands: `/help` "Returns the command list as { data: { reply } };
        // posts nothing". It was clipped at ten rows with no way to scroll.
        let mut s = open_with_messages(vec![message("m1", "hi", 1_000)], None);
        let help: Vec<String> = (0..40)
            .map(|i| format!("/command{i} does a thing"))
            .collect();
        s.finish_command("c1", "/help");
        s.append_notice("c1", &help.join("\n"));
        assert!(screen_text(&s, 70, 14).contains("/command39"));
        for _ in 0..39 {
            s.handle_key(key(KeyCode::Char('k')));
        }
        let top = screen_text(&s, 70, 14);
        assert!(top.contains("*** /command0 "), "{top}");
        assert!(!top.contains("you ·"), "nobody sent it: {top}");

        s.append_notice("other", "not for this thread");
        assert!(!screen_text(&s, 70, 14).contains("not for this"));
    }

    #[test]
    fn a_notice_cannot_be_deleted() {
        let mut s = open_with_messages(vec![], None);
        s.append_notice("c1", "commands: /me\n/dice");
        assert_eq!(s.handle_key(key(KeyCode::Char('d'))), CmailIntent::None);
        assert!(!screen_text(&s, 70, 14).contains("d delete"));
    }

    #[test]
    fn a_page_read_before_a_delete_does_not_undo_it() {
        let mut s = open_with_messages(vec![mine("m1", "secret", 1_000)], None);
        assert!(s.mark_deleted("c1", "m1"));
        s.apply_messages("c1", true, Ok((vec![mine("m1", "secret", 1_000)], None)));
        let text = screen_text(&s, 70, 14);
        assert!(!text.contains("secret"), "{text}");
    }

    // ---- deleting your own message (v0.9.8 § Delete a Message) -------------

    fn mine(id: &str, content: &str, timestamp: i64) -> CmailMessage {
        CmailMessage {
            sender_id: "uid-me".into(),
            sender_username: "me".into(),
            ..message(id, content, timestamp)
        }
    }

    #[test]
    fn only_new_mail_from_the_other_side_asks_to_be_marked_read() {
        let mut s = open_with_messages(vec![message("m1", "hi", 1_000)], None);
        // Your own message, echoed back: nothing unread.
        assert!(!s.apply_live_updates(
            "c1",
            vec![CmailMessageUpdate::Full(mine("m2", "yo", 2_000))]
        ));
        // A copy of one already held: nothing new.
        assert!(!s.apply_live_updates(
            "c1",
            vec![CmailMessageUpdate::Full(message("m1", "hi", 1_000))]
        ));
        // Another conversation's mail never touches this one.
        assert!(!s.apply_live_updates(
            "c2",
            vec![CmailMessageUpdate::Full(message("m3", "x", 3_000))]
        ));
        // New mail from alice in the open thread is unread until marked.
        assert!(s.apply_live_updates(
            "c1",
            vec![CmailMessageUpdate::Full(message("m4", "new", 4_000))]
        ));
    }

    #[test]
    fn d_then_y_deletes_your_own_message() {
        let mut s = open_with_messages(vec![mine("m1", "oops", 1_000)], None);
        assert!(screen_text(&s, 70, 12).contains("d delete"));
        assert_eq!(s.handle_key(key(KeyCode::Char('d'))), CmailIntent::None);
        assert!(screen_text(&s, 90, 12).contains("can't be undone"));
        assert_eq!(
            s.handle_key(key(KeyCode::Char('y'))),
            CmailIntent::DeleteMessage {
                conversation_id: "c1".into(),
                message_id: "m1".into()
            }
        );
    }

    #[test]
    fn any_other_key_cancels_the_delete() {
        let mut s = open_with_messages(vec![mine("m1", "oops", 1_000)], None);
        s.handle_key(key(KeyCode::Char('d')));
        assert_eq!(s.handle_key(key(KeyCode::Char('n'))), CmailIntent::None);
        assert_eq!(
            s.handle_key(key(KeyCode::Char('y'))),
            CmailIntent::None,
            "the arming is gone"
        );
    }

    #[test]
    fn leaving_the_conversation_disarms_the_delete() {
        let mut s = open_with_messages(vec![mine("m1", "oops", 1_000)], None);
        s.handle_key(key(KeyCode::Char('d')));
        s.handle_escape();
        s.open_conversation("c1");
        s.apply_messages("c1", true, Ok((vec![mine("m1", "oops", 1_000)], None)));
        assert!(!screen_text(&s, 90, 12).contains("can't be undone"));
        assert_eq!(s.handle_key(key(KeyCode::Char('y'))), CmailIntent::None);
    }

    #[test]
    fn a_stale_copy_never_undeletes_a_tombstone() {
        // A poll that left before the delete landed can answer after it. A
        // delete cannot be undone (§ Delete a Message), so its copy loses.
        let mut s = open_with_messages(vec![mine("m1", "oops", 1_000)], None);
        assert!(s.mark_deleted("c1", "m1"));
        s.apply_live("c1", vec![mine("m1", "oops", 1_000)]);
        let held = s.selected_message().unwrap();
        assert!(held.extras.deleted);
        assert_eq!(held.content, "[DELETED]");
    }

    #[test]
    fn the_other_persons_message_cannot_be_deleted() {
        let mut s = open_with_messages(vec![message("m1", "hi", 1_000)], None);
        assert!(!screen_text(&s, 70, 12).contains("d delete"));
        assert!(matches!(
            s.handle_key(key(KeyCode::Char('d'))),
            CmailIntent::Warn(m) if m.contains("your own")
        ));
    }

    #[test]
    fn a_deleted_message_becomes_a_tombstone_and_cannot_be_deleted_again() {
        let mut s = open_with_messages(
            vec![CmailMessage {
                extras: cs_api::MessageExtras {
                    gif_url: Some("https://cdn.example/a.gif".into()),
                    ..cs_api::MessageExtras::default()
                },
                ..mine("m1", "look", 1_000)
            }],
            None,
        );
        assert!(s.mark_deleted("c1", "m1"));
        let held = s.selected_message().unwrap();
        assert!(held.extras.deleted);
        assert_eq!(held.extras.gif_url, None);
        assert_eq!(held.content, "[DELETED]");
        assert_eq!(s.handle_key(key(KeyCode::Char('d'))), CmailIntent::None);
        assert!(
            !s.mark_deleted("other", "m1"),
            "only in its own conversation"
        );
    }

    #[test]
    fn a_live_delete_patch_reaches_the_held_message() {
        let mut s = open_with_messages(vec![message("m1", "secret", 1_000)], None);
        s.apply_live_updates(
            "c1",
            vec![
                CmailMessageUpdate::Partial {
                    id: "m1".into(),
                    patch: cs_api::CmailMessagePatch {
                        content: Some("[DELETED]".into()),
                        deleted: Some(true),
                    },
                },
                // A patch for a message not held is not a new message.
                CmailMessageUpdate::Partial {
                    id: "m9".into(),
                    patch: cs_api::CmailMessagePatch {
                        content: Some("ghost".into()),
                        deleted: None,
                    },
                },
            ],
        );
        let CmailMode::Conversation { messages, .. } = &s.mode else {
            panic!("conversation");
        };
        assert_eq!(messages.items.len(), 1);
        assert!(messages.items[0].extras.deleted);
        assert!(!screen_text(&s, 70, 12).contains("secret"));
    }

    #[test]
    fn the_inline_image_toggle_key_is_not_bound_in_browse_mode() {
        // `i` reaches the shell's global toggle, never this screen, so binding
        // it here would be a promise the screen cannot keep.
        let mut s = open_with_messages(vec![message("m1", "hi", 1_000)], None);
        assert_eq!(s.handle_key(key(KeyCode::Char('i'))), CmailIntent::None);
        assert!(!s.is_text_input(), "it must not focus the composer");
    }

    fn alt(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::ALT,
            kind: KeyEventKind::Press,
            state: KeyEventState::empty(),
        }
    }

    #[test]
    fn the_newline_keys_break_the_line_and_enter_sends_it_with_the_breaks() {
        // v0.9.1 § Send a Message: a C-Mail message may hold line breaks.
        let mut s = open_with_messages(vec![], None);
        composed(&mut s, "one");
        assert!(
            !matches!(
                s.handle_key(alt(KeyCode::Enter)),
                CmailIntent::SendMessage { .. }
            ),
            "Alt+Enter must not send"
        );
        for c in "two".chars() {
            s.handle_key(key(KeyCode::Char(c)));
        }
        s.handle_key(ctrl(KeyCode::Char('j')));
        for c in "three".chars() {
            s.handle_key(key(KeyCode::Char(c)));
        }
        assert_eq!(
            s.handle_key(key(KeyCode::Enter)),
            CmailIntent::SendMessage {
                conversation_id: "c1".into(),
                content: "one\ntwo\nthree".into(),
            }
        );
    }

    #[test]
    fn a_line_break_in_the_draft_starts_a_new_composer_row() {
        let mut s = open_with_messages(vec![], None);
        composed(&mut s, "one");
        s.handle_key(alt(KeyCode::Enter));
        for c in "two".chars() {
            s.handle_key(key(KeyCode::Char(c)));
        }
        let rows = render_rows(&s, 60, 14);
        let first = rows
            .iter()
            .position(|r| r.starts_with('›'))
            .expect("composer row");
        assert_eq!(rows[first].trim_end(), "› one", "{rows:#?}");
        assert!(rows[first + 1].contains("two"), "{rows:#?}");
    }

    #[test]
    fn a_paste_with_carriage_return_breaks_becomes_real_lines_in_a_conversation() {
        let mut s = open_with_messages(vec![], None);
        s.handle_key(key(KeyCode::Char('c')));
        s.paste_text("one\rtwo\r\nthree");
        assert_eq!(s.draft, "one\ntwo\nthree");
    }

    #[test]
    fn a_styled_conversation_message_is_not_exempt_from_the_line_limit() {
        // Only cIRC's § Send a Message says a styled message's line breaks
        // become spaces; C-Mail's does not, so its ten-line rule still applies.
        let mut s = open_with_messages(vec![], None);
        s.handle_key(key(KeyCode::Char('c')));
        let lines = (1..=11)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        s.paste_text(&format!("/rainbow {lines}"));
        let intent = s.handle_key(key(KeyCode::Enter));
        assert!(
            matches!(&intent, CmailIntent::Warn(msg) if msg.contains("too many lines")),
            "expected the line-limit warning, got {intent:?}",
        );
    }

    #[test]
    fn a_ten_line_conversation_draft_can_be_read_back_whole() {
        // The caret is pinned to the end here and the arrows scroll the thread,
        // so rows the composer does not show cannot be reached at all.
        let mut s = open_with_messages(vec![], None);
        s.handle_key(key(KeyCode::Char('c')));
        let draft = (1..=10)
            .map(|n| format!("line{n}"))
            .collect::<Vec<_>>()
            .join("\n");
        s.paste_text(&draft);
        let rows = render_rows(&s, 60, 30);
        for n in 1..=10 {
            assert!(
                rows.iter().any(|r| r.contains(&format!("line{n}"))),
                "line{n} is on screen:\n{}",
                rows.join("\n")
            );
        }
    }

    #[test]
    fn a_conversation_past_ten_lines_is_refused_and_the_draft_kept() {
        let mut s = open_with_messages(vec![], None);
        s.handle_key(key(KeyCode::Char('c')));
        let draft = (1..=11)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        s.paste_text(&draft);
        let intent = s.handle_key(key(KeyCode::Enter));
        assert!(
            matches!(&intent, CmailIntent::Warn(msg) if msg.contains("11 of 10")),
            "expected the line-limit warning, got {intent:?}",
        );
        assert!(s.outgoing.is_empty());
        assert_eq!(s.draft, draft);
    }

    #[test]
    fn a_conversation_draft_past_the_character_limit_warns_and_is_kept() {
        let mut s = open_with_messages(vec![], None);
        s.handle_key(key(KeyCode::Char('c')));
        let draft = "x".repeat(cs_api::MAX_MESSAGE_LEN + 10);
        s.paste_text(&draft);
        let intent = s.handle_key(key(KeyCode::Enter));
        assert!(
            matches!(&intent, CmailIntent::Warn(msg)
                if msg.contains("2058 of 2048 characters") && msg.contains("cut 10")),
            "expected the length warning, got {intent:?}",
        );
        assert!(s.outgoing.is_empty(), "nothing is queued, so nothing fails");
        assert_eq!(s.draft, draft, "the draft survives to be cut down");
    }

    #[test]
    fn a_conversation_draft_at_the_character_limit_sends() {
        let mut s = open_with_messages(vec![], None);
        s.handle_key(key(KeyCode::Char('c')));
        s.paste_text(&"x".repeat(cs_api::MAX_MESSAGE_LEN));
        assert!(matches!(
            s.handle_key(key(KeyCode::Enter)),
            CmailIntent::SendMessage { .. }
        ));
    }

    #[test]
    fn a_multi_line_last_message_previews_on_one_row_with_its_words_apart() {
        // ratatui drops a newline from a span, so drawn as-is this would read
        // "heyhow are you".
        let mut s = CmailScreen::new();
        let mut c = convo("c1", "alice");
        c.last_message = Some(message("m1", "hey\nhow are you", 1_000));
        s.apply_conversations(Ok(vec![c]));
        let joined = render_rows(&s, 60, 10).join("\n");
        assert!(joined.contains("hey how are you"), "{joined}");
        assert!(!joined.contains("heyhow"), "{joined}");
    }

    #[test]
    fn a_multi_line_message_renders_on_its_own_rows_in_the_thread() {
        // "Clients should render line breaks" (v0.9.1 § Send a Message).
        let s = open_with_messages(vec![message("m1", "first line\nsecond line", 1_000)], None);
        let rows = render_rows(&s, 60, 14);
        let at = rows
            .iter()
            .position(|r| r.contains("first line"))
            .expect("the first line is drawn");
        assert!(!rows[at].contains("second"), "{rows:#?}");
        assert!(rows[at + 1].contains("second line"), "{rows:#?}");
    }

    #[test]
    fn v_shows_the_original_of_a_rewritten_message() {
        let mut s = CmailScreen::new();
        s.apply_conversations(Ok(vec![convo("c1", "alice")]));
        s.open_conversation("c1");
        let styled = message_with("m1", "elite speak", 1, styled("l33t"));
        s.apply_messages("c1", true, Ok((vec![styled], None)));
        s.composing = false;
        let shown = screen_text(&s, 80, 14);
        assert!(!shown.contains("elite speak"), "{shown}");
        assert!(shown.contains("v reveal"), "{shown}");
        s.handle_key(key(KeyCode::Char('v')));
        assert!(screen_text(&s, 80, 14).contains("elite speak"));
    }
}
