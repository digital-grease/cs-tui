//! Top-level App state and event loop.
use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::event::{self, Event, KeyCode, KeyModifiers};
use cs_api::rtdb::{RtdbClient, SseEvent, SseEventKind};
use cs_api::{
    circ_message_updates_from_rtdb_event, circ_messages_path, circ_presence_path,
    circ_presence_updates_from_rtdb_event, cmail_message_updates_from_rtdb_event,
    cmail_presence_updates_from_rtdb_event, ApiError, Bookmark, CircMessage, CircMessageUpdate,
    CircPresenceResponse, CircPresenceUpdate, CircRoom, CircRoomUser, Client, CmailConversation,
    CmailMessage, CmailMessageUpdate, CmailPresenceUpdate, CmailTypingResponse, CmailTypingStatus,
    EndpointKey, Entry, EntryEdit, ErrorCode, FlagResponse, Follow, FollowsDirection, Guild,
    GuildMembership, GuildThread, JoinedGuild, Note, NoteRevision, Notification, NotificationType,
    NotificationsFilter, PokeResponse, ProfileUpdate, PromotedGuild, Reply, Settings,
    SettingsUpdate, Topic, UnreadCount, User, UserGuild,
};
use ratatui::layout::{Constraint, Direction, Layout, Rect, Size};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::DefaultTerminal;
use ratatui_image::picker::Picker;
use ratatui_image::protocol::Protocol;
use ratatui_image::{Image, Resize};
use tokio::sync::{mpsc, Notify};
use tokio::time::MissedTickBehavior;

use super::bookmarks::{BookmarksIntent, BookmarksScreen};
use super::circ::{CircIntent, CircScreen, CircStreamState, NickColors};
use super::cmail::{CmailIntent, CmailScreen};
use super::compose::{launch_editor, ComposeIntent, ComposeKind, ComposeScreen};
use super::edit_profile::{EditProfileIntent, EditProfileScreen};
use super::editor::{EditorIntent, EditorPurpose, EditorScreen};
use super::feed::{FeedIntent, FeedScreen, HeadUpdate};
use super::guild_detail::{GuildIntent, GuildScreen, GuildTab};
use super::guilds::{GuildsIntent, GuildsScreen};
use super::help::{HelpIntent, HelpOverlay};
use super::journal::{JournalIntent, JournalScreen};
use super::login::{LoginIntent, LoginScreen};
use super::menu::{MenuIntent, MenuOverlay};
use super::nav::{render_tab_bar, RootKind, TabBarStatus};
use super::notifications::{NotificationsIntent, NotificationsScreen};
use super::post_detail::{PostDetailIntent, PostDetailScreen};
use super::profile::{ProfileIntent, ProfileScreen, ProfileTab, ProfileTarget};
use super::programs::{ProgramsIntent, ProgramsScreen};
use super::search::{SearchIntent, SearchScreen};
use super::settings_screen::{SettingsIntent, SettingsScreen};
use super::shuffle::ShufflePool;
use super::theme::{ColorMode, Theme, ThemeKind};
use super::toast::Toast;
use super::topic_feed::{TopicFeedIntent, TopicFeedScreen};
use super::topics::{TopicsIntent, TopicsScreen};
use crate::session::Session;

/// A shuffled track that ends with less than this much reported progress is
/// counted as a failed play (yt-dlp resolution errors kill mpv near-instantly,
/// before any position report lands) — but only when the wall-clock check
/// below agrees, since a broken IPC socket also leaves the position at zero
/// for a track that actually played in full.
const SUSPECT_END_SECS: f64 = 5.0;

/// Wall-clock corroboration for [`SUSPECT_END_SECS`]: an end only counts as a
/// failure when the mpv process also lived for less than this long.
const SUSPECT_WALL_TIME: Duration = Duration::from_secs(10);

/// Turn shuffle off after this many consecutive suspect endings, so a mass
/// failure (network down, yt-dlp broken) can't spin mpv in a loop.
const SUSPECT_END_LIMIT: u8 = 3;

/// How many played tracks `<` / `>` can navigate back through.
const PLAY_HISTORY_CAP: usize = 50;

/// How long the C-Mail composer may sit untouched before the typing flag is
/// withdrawn, matching the ~2.5s the website uses (v0.8.4 § Typing Indicator).
/// Waiting for the server's own `staleAfterMs` instead would leave "…is
/// typing" up on the other screen for seconds after the user stopped.
const TYPING_IDLE_AFTER: Duration = Duration::from_millis(2_500);

/// The whole budget for the `DELETE`s that withdraw what we publish about the
/// user when the session ends (§ Leave a Room, § Typing Indicator).
///
/// Both are state the server expires on its own, so overrunning this costs at
/// most one staleness window of stale presence on somebody else's screen. A
/// client that cannot exit is worse, hence the hard cap.
const BROADCAST_TEARDOWN_GRACE: Duration = Duration::from_millis(1_500);

/// Floor on the gap between two cIRC presence heartbeats (§ Announce Your
/// Presence). The spec asks for an extra beat the moment the user wakes up or
/// goes quiet, and a keystroke is what tells us that; without a floor, a fast
/// typist would spend the room's whole 15/min budget on wake-up beats.
const CIRC_PRESENCE_MIN_GAP: Duration = Duration::from_secs(5);

/// How long the presence heartbeat waits after a failed beat before trying
/// again. Deliberately slower than the server's cadence: a room we cannot
/// announce in is one we are simply invisible in, which is not worth retrying
/// hard enough to eat the budget the successful path needs.
const CIRC_PRESENCE_RETRY: Duration = Duration::from_secs(30);

/// The RTDB node carrying a C-Mail conversation's live typing indicator
/// (v0.8.4 § Reading in real time). cs-api exposes a path helper for the two
/// cIRC nodes but not for this one, so the shape lives here.
fn cmail_presence_path(conversation_id: &str) -> String {
    format!("/dm_presence/{conversation_id}")
}

/// Outbound C-Mail typing-flag bookkeeping (v0.8.4 § Typing Indicator).
///
/// The screen deliberately has no clock: it reports "the composer holds an
/// unsent draft" on every keystroke and the shell decides what that costs in
/// requests. That decision is entirely here: at most one `POST` per the
/// server's `heartbeatMs`, a `DELETE` once the composer has been quiet for
/// [`TYPING_IDLE_AFTER`], and nothing at all when the broadcast is switched off
/// in config.
#[derive(Debug, Default)]
struct TypingPublisher {
    /// The conversation a flag is currently published on, and when it was last
    /// posted. `None` means we are publishing nothing, so there is nothing to
    /// withdraw either.
    published: Option<(String, Instant)>,
    /// When the user last touched the composer, for the idle timeout.
    last_typed: Option<Instant>,
    /// The refresh cadence, read off the last successful `POST` rather than
    /// assumed. `None` until one has answered.
    heartbeat: Option<Duration>,
    /// The conversation a `POST` was last ATTEMPTED on, and when, successful or
    /// not.
    ///
    /// A failure clears `published`, since the flag is not actually live. That
    /// alone would make [`Self::due`] true again immediately and retry on every
    /// 1 s tick, hammering a server that just refused (or a network that is
    /// down). Holding the attempt separately keeps the retry on the server's own
    /// cadence, while staying keyed to the conversation so switching to a
    /// different one still publishes at once.
    last_attempt: Option<(String, Instant)>,
}

impl TypingPublisher {
    /// The refresh cadence, falling back to cs-api's documented default until a
    /// response has named one.
    fn heartbeat(&self) -> Duration {
        self.heartbeat
            .unwrap_or_else(|| CmailTypingResponse::default().heartbeat())
    }

    /// Whether a fresh `POST` is due for `conversation_id`. A conversation we
    /// are not currently publishing on is always due, which is what makes the
    /// first keystroke publish immediately.
    fn due(&self, conversation_id: &str, now: Instant) -> bool {
        match &self.published {
            Some((id, sent_at)) if id == conversation_id => {
                now.duration_since(*sent_at) >= self.heartbeat()
            }
            // Not publishing: due, unless an attempt on THIS conversation that
            // failed is still inside the cadence, which would otherwise retry on
            // every tick. A different conversation is always due.
            _ => match &self.last_attempt {
                Some((id, at)) if id == conversation_id => {
                    now.duration_since(*at) >= self.heartbeat()
                }
                _ => true,
            },
        }
    }

    /// Whether the composer has been quiet long enough to take the flag down.
    /// An untouched publisher counts as idle, so a flag can never outlive the
    /// keystrokes that raised it.
    fn is_idle(&self, now: Instant) -> bool {
        match self.last_typed {
            Some(at) => now.duration_since(at) >= TYPING_IDLE_AFTER,
            None => true,
        }
    }

    /// Record a keystroke in the composer.
    fn touch(&mut self) {
        self.last_typed = Some(Instant::now());
    }

    /// Record that the flag has just been posted for `conversation_id`.
    fn mark_sent(&mut self, conversation_id: &str) {
        let now = Instant::now();
        self.published = Some((conversation_id.to_string(), now));
        self.last_attempt = Some((conversation_id.to_string(), now));
    }

    /// Whether the flag we are publishing is on `conversation_id`.
    fn published_on(&self, conversation_id: &str) -> bool {
        self.published
            .as_ref()
            .is_some_and(|(id, _)| id == conversation_id)
    }

    /// Stop tracking the published flag and say which conversation it was on,
    /// so the caller can decide whether it needs a `DELETE`.
    fn take_published(&mut self) -> Option<String> {
        self.last_typed = None;
        self.published.take().map(|(id, _)| id)
    }
}

/// Connectivity / auth signal distilled from a background `ApiError`, delivered
/// out-of-band via [`BgEvent::ApiSignal`]. This is the typed side-channel that
/// lets the main loop react to network/session conditions centrally — driving
/// the offline indicator, the rate-limit toast, and session-expiry logout —
/// without every screen re-deriving them from an error string. The per-screen
/// `Result<_, String>` path is left untouched; this rides alongside it.
#[derive(Debug, Clone, Copy)]
pub enum ApiSignal {
    /// A transport failure — we never reached the server.
    Offline,
    /// The server answered but rate-limited us; carries its retry hint.
    RateLimited { retry_after_secs: u64 },
    /// A 401 outlived the client's refresh-once, so the session is dead.
    SessionExpired,
    /// The server refused the account itself: banned, deleted, or scheduled
    /// for deletion (v0.9.8 § Login, § Refresh Token: "Every authenticated
    /// endpoint returns them too"). The session is as dead as on
    /// `SessionExpired`, but the reason is the one thing the user can act on.
    AccountRefused(cs_api::AccountStatus),
    /// The account's email address is not verified, so the server is refusing
    /// every authenticated call with `403 EMAIL_NOT_VERIFIED` (v0.8.4
    /// § Access). The session itself is fine, so this must not log anyone out:
    /// the cure is Resend Verification Email plus a click in the inbox.
    EmailNotVerified,
    /// The server answered normally (or with a non-transport error) — proof
    /// we're online; clears any offline state.
    Online,
}

/// Background-task result delivered to the main loop via `mpsc`.
#[derive(Debug)]
pub enum BgEvent {
    /// Out-of-band connectivity/auth signal (see [`ApiSignal`]); rides alongside
    /// the per-screen result events below.
    ApiSignal(ApiSignal),
    LoginResult(Result<String, String>),
    FeedInitial(Result<(Vec<Entry>, Option<String>), String>),
    /// A later page. Every "more" event names the cursor it was asked with, and
    /// counts only while that is still where the list ends: a page asked for
    /// before a reload would otherwise be appended past a hole.
    FeedMore {
        after: Option<String>,
        result: Result<(Vec<Entry>, Option<String>), String>,
    },
    /// The newest feed page from the background poll — prepended without moving
    /// the user's scroll position. Only emitted while the feed is on screen.
    FeedHead(Vec<Entry>),
    /// A newer cs-tui release exists. Only ever sent when one was found, so
    /// there is no "up to date" case to handle.
    ///
    /// `announce` is false once this version has already been mentioned, which
    /// the background check decides so that the handler needs no disk access and
    /// stays testable.
    UpdateAvailable {
        release: crate::update::Release,
        announce: bool,
    },
    /// A fresh notifications page, tagged with the query generation that asked
    /// for it so a response from a superseded filter can be dropped.
    NotificationsInitial(u64, Result<(Vec<Notification>, Option<String>), String>),
    NotificationsMore(u64, Result<(Vec<Notification>, Option<String>), String>),
    CmailConversations(Result<Vec<CmailConversation>, String>),
    CmailMessages {
        conversation_id: String,
        /// `true` for a fresh load / refresh / post-send reload (`before` was
        /// `None`); `false` for a scroll-back older page. Drives whether the list
        /// is replaced or prepended, and whether the open marks the thread read.
        initial: bool,
        result: Result<(Vec<CmailMessage>, Option<String>), String>,
    },
    /// Messages delivered over the live RTDB stream for the open conversation,
    /// tagged with the stream generation that produced them so a superseded
    /// stream's late events are dropped.
    CmailLive {
        conversation_id: String,
        epoch: u64,
        /// Whole messages, and since v0.9.8 the patches a delete can arrive
        /// as. The REST poll only ever sends whole ones.
        updates: Vec<CmailMessageUpdate>,
    },
    /// Typing-indicator changes decoded from the conversation's
    /// `dm_presence/<conversationId>` node (§ Reading in real time). Shares the
    /// message stream's generation, so leaving the thread drops late events.
    CmailTypingLive {
        conversation_id: String,
        epoch: u64,
        updates: Vec<CmailPresenceUpdate>,
    },
    /// The one-shot `GET /v1/cmail/:conversationId/typing` fired on open, so an
    /// indicator that was already up shows before the stream's first event
    /// (§ Typing Indicator). Failures are dropped: the stream is the real
    /// source and this is only a head start.
    CmailTypingRead {
        conversation_id: String,
        epoch: u64,
        status: Box<CmailTypingStatus>,
    },
    /// Result of publishing our own typing flag. The response carries the
    /// cadence the shell must refresh at, which the spec is explicit about
    /// reading off the response rather than hard-coding.
    CmailTypingSet {
        conversation_id: String,
        result: Result<Box<CmailTypingResponse>, String>,
    },
    /// `start` is what the C-Mail screen was told to wait for: a conversation
    /// that arrives after the reader opened another joins the list only.
    CmailStarted {
        start: u64,
        result: Result<CmailConversation, String>,
    },
    /// The debounce after live mail arrived in the open thread has run out:
    /// mark it read if it is still the one open.
    CmailReadDue {
        conversation_id: String,
        epoch: u64,
    },
    CmailSent {
        conversation_id: String,
        /// The sent text, to correlate the result with its optimistic entry.
        content: String,
        /// `Ok(Some(reply))` when the server answered a command inline
        /// instead of posting (`/help`).
        result: Result<Option<String>, String>,
    },
    CircRooms(Result<Vec<CircRoom>, String>),
    CircMessages {
        room_id: String,
        initial: bool,
        result: Result<(Vec<CircMessage>, Option<String>), String>,
    },
    /// Live changes to the open room's messages (§ Reading a room in real
    /// time). Carries *updates* rather than messages because a v0.8.4 deletion
    /// arrives as a patch on an existing message, and a patch decoded as a
    /// whole message would blank the row it lands on.
    CircLive {
        room_id: String,
        epoch: u64,
        updates: Vec<CircMessageUpdate>,
    },
    /// The room's user list from `GET /v1/circ/:roomId/users`
    /// (§ Who's in a room), fetched on open and whenever the roster pane is
    /// re-opened.
    CircRoomUsers {
        room_id: String,
        epoch: u64,
        result: Result<Vec<CircRoomUser>, String>,
    },
    /// Live changes to the room's user list, decoded from its
    /// `chat_presence/<roomId>` node (§ Reading a room in real time).
    CircPresenceLive {
        room_id: String,
        epoch: u64,
        updates: Vec<CircPresenceUpdate>,
    },
    /// A presence heartbeat's answer (§ Announce Your Presence). Its
    /// `staleAfterMs` / `idleAfterMs` are the thresholds the roster is filtered
    /// and marked by, so the response is handed to the screen rather than only
    /// used to time the next beat.
    CircPresenceBeat {
        room_id: String,
        epoch: u64,
        response: Box<CircPresenceResponse>,
    },
    /// What the open room's live message stream is doing, for the header
    /// indicator. Epoch-tagged like every other room event, so a report from a
    /// stream the reader has left is dropped.
    CircStreamState {
        room_id: String,
        epoch: u64,
        state: CircStreamState,
    },
    CircSent {
        room_id: String,
        content: String,
        /// An inline command reply (e.g. `/help`), surfaced as a toast.
        reply: Option<String>,
        result: Result<(), String>,
    },
    /// Result of `DELETE /v1/circ/:roomId/messages/:messageId`
    /// (§ Delete Your Message). The delete is soft and cannot be undone, and
    /// its three refusals each get their own line, so `Err` already carries the
    /// text to show.
    CircMessageDeleted {
        room_id: String,
        message_id: String,
        result: Result<(), String>,
        /// The server said it was already deleted (`409`): the tombstone is
        /// right whatever this client held.
        already_deleted: bool,
    },
    /// Result of deleting one of the reader's own C-Mail messages (v0.9.8
    /// § Delete a Message). `Err` carries the line to show.
    CmailMessageDeleted {
        conversation_id: String,
        message_id: String,
        result: Result<(), String>,
        /// The server said it was already deleted (`409`), so the tombstone
        /// is right whatever this client thought.
        already_deleted: bool,
    },
    /// Result of a `/mute` or `/unmute` command (§ Commands, "Muting"), which
    /// posts nothing and answers with a reply line.
    CircMuted {
        room_id: String,
        result: Result<String, String>,
    },
    /// The handles muted in `room_id`, read from Settings' `mutedUsersByRoom`
    /// (§ Commands, "Muting"). Nothing is filtered server-side, so this list is
    /// what the room view hides. Emitted on room open and after a mute command
    /// resolves.
    CircMutedUsers {
        room_id: String,
        usernames: Vec<String>,
    },
    /// The `colorNicknames` setting (v0.9.0 § Settings), read by the same
    /// settings fetch that loads a room's mute list, so opening a room picks up
    /// the reader's choice at no extra request.
    CircNickColors(bool),
    /// § Settings `defaultPublicPost`, read as a new post is started.
    PublicByDefault(bool),
    SearchResults(Result<cs_api::SearchPreview, String>),
    /// What reading one search post hit's entry said about its content
    /// warning (see [`super::search`]).
    SearchPostChecked {
        post_id: String,
        check: super::search::PostCheck,
    },
    /// The program gallery (v0.8.10 § Programs). `more` marks a follow-up page
    /// so it appends rather than replacing.
    ProgramsListed {
        epoch: u64,
        more: bool,
        result: Result<(Vec<cs_api::Program>, Option<String>), String>,
    },
    /// A fetched source, tagged with the program it was asked for: a slow
    /// response must not be painted into whatever program happens to be open
    /// when it lands.
    ProgramSourceLoaded {
        program_id: String,
        result: Result<cs_api::ProgramSource, String>,
    },
    /// A finished publish, already reduced to the line to show the reader —
    /// the three outcomes (§ Publish) read differently and only the spawn has
    /// the response to tell them apart.
    ProgramPublished(Result<String, String>),
    ProgramRecalled(Result<String, String>),
    /// A source written to disk, or why it could not be.
    ProgramSourceSaved(Result<String, String>),
    /// Result of a background C-Mail unread poll: the total unread count and,
    /// when any conversation is unread, the display name of the most recently
    /// active unread sender (drives the "new mail" toast).
    CmailUnread {
        count: u32,
        latest_from: Option<String>,
    },
    NotificationMarkedRead,
    /// A single mark-read failed; roll back the optimistic local change.
    NotificationMarkFailed {
        notification_id: String,
    },
    AllNotificationsMarked,
    /// Mark-all-read failed; the optimistic "all read" must be resynced.
    AllNotificationsMarkFailed,
    BookmarksInitial(Result<(Vec<Bookmark>, Option<String>), String>),
    BookmarksMore {
        after: Option<String>,
        result: Result<(Vec<Bookmark>, Option<String>), String>,
    },
    BookmarkRemoved,
    /// A bookmark removal failed; the optimistic local removal must be undone.
    BookmarkRemoveFailed,
    /// Result of bookmarking a post from the feed / post detail.
    BookmarkCreated(Result<String, String>),
    /// The jukebox player for generation `token` stopped (track ended, stopped,
    /// or mpv exited). Clears the now-playing bar if it's still the current one.
    PlaybackEnded {
        token: u64,
    },
    /// A progress update (position/duration in seconds) polled from mpv for
    /// generation `token`. Feeds the now-playing bar's time readout and gauge.
    PlaybackProgress {
        token: u64,
        position_secs: f64,
        duration_secs: f64,
    },
    /// Tracks collected by the background shuffle refill (a bounded walk of the
    /// jukebox, `GET /v1/posts?audio=1`), plus the cursor where the next walk
    /// should resume. `Err` only when a whole walk
    /// produced nothing (a partial walk that found tracks reports `Ok`).
    /// `epoch` guards against a walk superseded by logout or shuffle-off.
    ShuffleTracks {
        epoch: u64,
        result: Result<(Vec<super::audio::JukeboxTrack>, Option<String>), String>,
    },
    /// A page from the background topics warm-up. `complete` is true on the last
    /// page (or when the fill gives up); `epoch` guards against a superseded run.
    TopicsPrefetched {
        epoch: u64,
        topics: Vec<Topic>,
        complete: bool,
    },
    /// The user's followed/muted topic slugs, fetched from settings.
    TopicPrefsLoaded {
        epoch: u64,
        result: Result<(Vec<String>, Vec<String>), String>,
    },
    /// Result of a follow/mute PATCH; on failure we resync from the server.
    TopicPrefsSaved(Result<(), String>),
    TopicFeedInitial {
        slug: String,
        result: Result<(Vec<Entry>, Option<String>), String>,
    },
    TopicFeedMore {
        slug: String,
        after: Option<String>,
        result: Result<(Vec<Entry>, Option<String>), String>,
    },
    DetailRepliesInitial {
        post_id: String,
        result: Result<(Vec<Reply>, Option<String>), String>,
    },
    DetailRepliesMore {
        post_id: String,
        after: Option<String>,
        result: Result<(Vec<Reply>, Option<String>), String>,
    },
    OpenPostDetail {
        /// [`App::nav`] when it was asked for. A post that arrives after the
        /// reader has gone elsewhere stays closed: pushed over an editor, it
        /// turned the next letters typed into commands.
        nav: u64,
        result: Result<Entry, String>,
        highlight_reply_id: Option<String>,
    },
    /// Current watch state for an open post detail, fetched on open. `Err` is
    /// ignored (the indicator just stays unknown); connectivity is noted via the
    /// usual signal path.
    WatchStatus {
        post_id: String,
        result: Result<bool, String>,
    },
    /// Result of a watch/unwatch toggle. `Ok(watching)` is the authoritative new
    /// state; `Err` rolls back the optimistic flip and warns.
    WatchToggled {
        post_id: String,
        result: Result<bool, String>,
    },
    /// The reader's attendance at a post's event (v0.9.8 § Attendance
    /// Status), from the fetch on open (`toggled == false`) or from an attend
    /// or stop-attending call (`toggled == true`), which answer the same way.
    Attendance {
        post_id: String,
        toggled: bool,
        result: Result<cs_api::Attendance, String>,
    },
    /// A page of an event's attendees (v0.9.8 § List Attendees). `more` is
    /// false for the first page.
    Attendees {
        post_id: String,
        more: bool,
        result: Result<(Vec<cs_api::Attendee>, Option<String>), String>,
    },
    /// The unread-notification total from `GET /v1/notifications/unread-count`
    /// (v0.8.6 § Unread Count). The whole struct travels, not just the number:
    /// above 100 unread the server counts only the 100 most recent and the
    /// badge has to read "99+" instead of the figure, which `count` alone
    /// cannot say.
    UnreadCount(u64, UnreadCount),
    ProfileUser {
        target: ProfileTarget,
        result: Result<User, String>,
    },
    ProfilePosts {
        target: ProfileTarget,
        /// The cursor of a later page; `None` for the first.
        after: Option<String>,
        result: Result<(Vec<Entry>, Option<String>), String>,
    },
    ProfileReplies {
        target: ProfileTarget,
        /// The cursor of a later page; `None` for the first.
        after: Option<String>,
        result: Result<(Vec<Reply>, Option<String>), String>,
    },
    ProfileFollowers {
        target: ProfileTarget,
        /// The cursor of a later page; `None` for the first.
        after: Option<String>,
        result: Result<(Vec<Follow>, Option<String>), String>,
    },
    ProfileFollowing {
        target: ProfileTarget,
        /// The cursor of a later page; `None` for the first.
        after: Option<String>,
        result: Result<(Vec<Follow>, Option<String>), String>,
    },
    /// Every guild the viewed profile's owner is in (v0.8.6 § List a User's
    /// Guilds). No `more` flag and no cursor: the endpoint answers with at most
    /// six rows and never paginates, so each result replaces the tab outright.
    ProfileGuilds {
        target: ProfileTarget,
        result: Result<Vec<UserGuild>, String>,
    },
    /// `Ok(Some(follow_id))` on follow, `Ok(None)` on unfollow.
    ProfileFollowToggled {
        target: ProfileTarget,
        result: Result<Option<String>, String>,
    },
    /// The own profile was changed, by the edit form named or by a pin.
    ProfileUpdated {
        form: Option<u64>,
        result: Result<User, String>,
    },
    /// Ok carries (post_id, final slug) — the server may suffix the slug on
    /// collision, so we echo what was actually stored.
    ///
    /// `form` in this and every other submit result is the id of the compose
    /// form it came from: the reader may have left it, or be writing another.
    EntryCreated {
        form: u64,
        result: Result<(String, Option<String>), String>,
    },
    ReplyCreated {
        form: u64,
        post_id: String,
        result: Result<String, String>,
    },
    EntryDeleted {
        post_id: String,
        result: Result<(), String>,
    },
    /// Result of `PATCH /v1/posts/:id` (§ Edit Entry). `Ok` carries only the
    /// echoed post id, so the patch rides along to be folded into the open
    /// screen while the authoritative re-read is in flight.
    EntryEdited {
        form: u64,
        edit: Box<EntryEdit>,
        result: Result<String, String>,
    },
    /// Result of `PATCH /v1/replies/:id` (§ Edit Reply). `Ok` carries the
    /// echoed reply id; `content` is what was sent, for the same local fold.
    ReplyEdited {
        form: u64,
        content: String,
        result: Result<String, String>,
    },
    /// A single entry re-read after an edit, since the PATCH answers with an id
    /// rather than the updated resource. Applied to whichever screen is showing
    /// that entry, in place.
    EntryRefreshed {
        post_id: String,
        result: Result<Entry, String>,
    },
    /// Result of any of the three flag endpoints (§ Flag an Entry, § Flag a
    /// Reply, § Flag a Message). They share one response shape and one budget,
    /// so they share one event: a repeat report is a success with
    /// `alreadyFlagged`, never an error.
    Flagged(Result<FlagResponse, String>),
    /// Result of `POST /v1/users/:username/poke` (§ Poke a User).
    Poked(Result<PokeResponse, String>),
    /// Result of `POST /v1/auth/resend-verification` (§ Resend Verification
    /// Email), the documented cure for `403 EMAIL_NOT_VERIFIED`.
    VerificationResent(Result<bool, String>),
    /// The signed-in account's user id, read from the RTDB uid inside the id
    /// token. Tells the cIRC screen which messages are the user's own.
    ViewerIdentity(String),
    NotesInitial(Result<(Vec<Note>, Option<String>), String>),
    NotesMore {
        after: Option<String>,
        result: Result<(Vec<Note>, Option<String>), String>,
    },
    NoteRevisions {
        note_id: String,
        /// A later page (`true`) or the first (`false`).
        more: bool,
        result: Result<(Vec<NoteRevision>, Option<String>), String>,
    },
    /// A journal note was written, new or edited.
    NoteSaved {
        form: u64,
        result: Result<String, String>,
    },
    /// A journal note delete finished. `Err` carries the message to show.
    NoteDeleted(Result<(), String>),
    SettingsLoaded(Result<Settings, String>),
    SettingsSaved(Result<Settings, String>),
    GuildsInitial(Result<(Vec<Guild>, Option<String>), String>),
    GuildsMore {
        after: Option<String>,
        result: Result<(Vec<Guild>, Option<String>), String>,
    },
    GuildInfo {
        slug: String,
        result: Result<Guild, String>,
    },
    GuildThreadsInitial {
        slug: String,
        result: Result<(Vec<GuildThread>, Option<String>), String>,
    },
    GuildThreadsMore {
        slug: String,
        after: Option<String>,
        result: Result<(Vec<GuildThread>, Option<String>), String>,
    },
    GuildMembersInitial {
        slug: String,
        result: Result<(Vec<GuildMembership>, Option<String>), String>,
    },
    GuildMembersMore {
        slug: String,
        after: Option<String>,
        result: Result<(Vec<GuildMembership>, Option<String>), String>,
    },
    GuildJoined {
        slug: String,
        result: Result<JoinedGuild, String>,
    },
    GuildLeft {
        slug: String,
        result: Result<String, String>,
    },
    /// Result of `POST /v1/guilds/:slug/promote` (v0.8.6 § Change Your Guild
    /// Badge): the badge moves onto an apprenticeship and the guild it replaces
    /// becomes an apprenticeship in turn, so nothing is left.
    GuildPromoted {
        slug: String,
        result: Result<PromotedGuild, String>,
    },
    /// The signed-in account's own guilds (v0.8.6 § List a User's Guilds),
    /// re-read after every membership write. The guild screen needs them to say
    /// which guild wears the badge and how many apprenticeships are already
    /// held, so it can refuse a sixth without spending a join to learn it.
    OwnGuilds(Result<Vec<UserGuild>, String>),
    GuildThreadCreated {
        form: u64,
        slug: String,
        result: Result<String, String>,
    },
    ImageFetched {
        /// Which screen asked. A post id for post detail, a room id for cIRC:
        /// the bytes are dropped unless that screen is still the one showing,
        /// so navigating away mid-fetch cannot paint a picture into a room it
        /// does not belong to.
        owner: ImageOwner,
        url: String,
        result: Result<Vec<u8>, String>,
    },
}

/// Sends background results to the run loop, stamped with the sign-in they
/// were asked for under.
///
/// A task started before a logout can answer after the next account has signed
/// in. Its results (someone else's mail, or a 401 for a session already
/// replaced) must not reach that account, so a stale sender refuses to send,
/// which also ends any loop that stops on a send error.
#[derive(Clone)]
pub(crate) struct BgSender {
    tx: mpsc::UnboundedSender<(u64, BgEvent)>,
    login: u64,
    current: Arc<AtomicU64>,
}

/// The run loop's end of [`BgSender`]. Drops what a past sign-in left queued.
pub(crate) struct BgReceiver {
    rx: mpsc::UnboundedReceiver<(u64, BgEvent)>,
    current: Arc<AtomicU64>,
}

/// The result had nowhere to go: the app is closing or the sign-in is over.
#[derive(Debug)]
pub(crate) struct Unsent;

pub(crate) fn bg_channel() -> (BgSender, BgReceiver) {
    let (tx, rx) = mpsc::unbounded_channel();
    let current = Arc::new(AtomicU64::new(0));
    let sender = BgSender {
        tx,
        login: 0,
        current: current.clone(),
    };
    (sender, BgReceiver { rx, current })
}

impl BgSender {
    pub(crate) fn send(&self, ev: BgEvent) -> Result<(), Unsent> {
        if !ev.belongs_to(self.login, &self.current) {
            return Err(Unsent);
        }
        self.tx.send((self.login, ev)).map_err(|_| Unsent)
    }

    /// Nobody will read what this sends, so there is no point going on.
    pub(crate) fn is_closed(&self) -> bool {
        self.tx.is_closed() || self.login != self.current.load(Ordering::SeqCst)
    }

    /// The signed-in account is leaving: every clone handed out so far goes
    /// stale, and this one starts afresh.
    fn end_login(&mut self) {
        self.login = self.current.fetch_add(1, Ordering::SeqCst) + 1;
    }
}

impl BgReceiver {
    async fn recv(&mut self) -> Option<BgEvent> {
        loop {
            let (login, ev) = self.rx.recv().await?;
            if ev.belongs_to(login, &self.current) {
                return Some(ev);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn try_recv(&mut self) -> Result<BgEvent, mpsc::error::TryRecvError> {
        self.rx.try_recv().map(|(_, ev)| ev)
    }
}

impl BgEvent {
    /// Whether an event sent under sign-in `login` may still be handled. The
    /// update check is about the program, not an account.
    fn belongs_to(&self, login: u64, current: &AtomicU64) -> bool {
        login == current.load(Ordering::SeqCst) || matches!(self, Self::UpdateAvailable { .. })
    }
}

/// The nearest screen of one kind, on top or under others, optionally the one
/// that matches a condition.
///
/// A result belongs to the screen that asked for it, wherever that is now.
/// Matching only the top one left whatever `Ctrl+F` or a profile had covered
/// "loading" (or saving, or sending) for good, with its keys refused.
macro_rules! held {
    ($app:expr, $kind:ident) => {
        held!($app, $kind, s if true)
    };
    ($app:expr, $kind:ident, $s:ident if $is:expr) => {
        std::iter::once(&mut $app.screen)
            .chain($app.back_stack.iter_mut().rev())
            .find_map(|screen| match screen {
                Screen::$kind($s) if $is => Some($s),
                _ => None,
            })
    };
}

/// Who a fetched image belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageOwner {
    /// A post-detail screen, keyed by post id.
    Post(String),
    /// A cIRC room, keyed by room id.
    CircRoom(String),
    /// A C-Mail conversation, keyed by conversation id.
    CmailConversation(String),
    /// The feed. Unkeyed: there is only one, and its entries persist across
    /// refreshes, so bytes are never delivered to the wrong list.
    Feed,
}

#[allow(clippy::large_enum_variant)] // Boxing isn't worth the indirection here.
pub enum Screen {
    Login(LoginScreen),
    Feed(FeedScreen),
    Notifications(NotificationsScreen),
    Cmail(CmailScreen),
    Circ(CircScreen),
    Bookmarks(BookmarksScreen),
    Topics(TopicsScreen),
    TopicFeed(TopicFeedScreen),
    PostDetail(PostDetailScreen),
    Profile(ProfileScreen),
    EditProfile(EditProfileScreen),
    Compose(ComposeScreen),
    Editor(EditorScreen),
    Journal(JournalScreen),
    Settings(SettingsScreen),
    Guilds(GuildsScreen),
    Guild(GuildScreen),
    Search(SearchScreen),
    /// The program registry (v0.8.10 § Programs), a tab-bar root of its own.
    Programs(ProgramsScreen),
}

impl Screen {
    fn is_login(&self) -> bool {
        matches!(self, Screen::Login(_))
    }

    /// The id of a form that sends itself, and whether it is being sent.
    fn form(&self) -> Option<(u64, bool)> {
        match self {
            Screen::Compose(s) => Some((s.id, s.submitting)),
            Screen::EditProfile(s) => Some((s.id, s.submitting)),
            _ => None,
        }
    }

    /// Hand a form the outcome of its submit.
    fn finish_form(&mut self, result: Result<(), String>) {
        match self {
            Screen::Compose(s) => s.finish_submit(result),
            Screen::EditProfile(s) => s.finish_submit(result),
            _ => {}
        }
    }

    /// Whether this is something being written that is not on its way yet.
    fn holds_draft(&self) -> bool {
        matches!(self, Screen::Editor(_)) || self.form().is_some_and(|(_, sending)| !sending)
    }

    /// Whether a destructive key was pressed and the screen is waiting for the
    /// `y`. The next key answers that question, whatever it is, so it must not
    /// be taken by a global shortcut that leaves the question standing.
    fn awaits_confirmation(&self) -> bool {
        match self {
            Screen::Bookmarks(s) => s.confirming_delete.is_some(),
            Screen::Journal(s) => s.confirming_delete.is_some(),
            Screen::PostDetail(s) => s.confirming_delete,
            Screen::Guild(s) => s.confirming.is_some(),
            Screen::Cmail(s) => s.is_confirming_delete(),
            Screen::Circ(s) => s.is_confirming_delete(),
            _ => false,
        }
    }

    /// Screens with inline text entry, where printable keys (like `?`) must
    /// reach the focused field rather than triggering global shortcuts.
    fn accepts_text_input(&self) -> bool {
        match self {
            Screen::Login(_) | Screen::Compose(_) | Screen::EditProfile(_) | Screen::Editor(_) => {
                true
            }
            Screen::Cmail(s) => s.is_text_input(),
            Screen::Circ(s) => s.is_text_input(),
            Screen::Search(s) => s.is_editing(),
            // The publish form and the save-path prompt capture printable keys.
            Screen::Programs(s) => s.is_text_input(),
            // The flag-reason prompts (`F`) are single-line fields, so while one
            // is open every printable key belongs to it, not to a global.
            Screen::Feed(s) => s.is_text_input(),
            Screen::TopicFeed(s) => s.is_text_input(),
            Screen::PostDetail(s) => s.is_text_input(),
            // The topics search box captures printable keys while open.
            Screen::Topics(s) => s.is_filtering(),
            // Settings has only toggles, cyclable choices, and read-only fields —
            // no free text — so the section arrows always stay active there.
            _ => false,
        }
    }
}

/// Intent captured from a screen before we drop its borrow on `self.screen`.
#[derive(Debug, PartialEq)]
enum Action {
    /// Say something to the reader as a transient toast.
    Warn(String),
    /// Put text on the reader's clipboard.
    CopyText {
        text: String,
    },
    /// Jump to a cIRC room named by a notification, remembering where from.
    CircDeepLink {
        room_slug: String,
    },
    None,
    Quit,
    LoginSubmit {
        email: String,
        password: String,
    },
    FeedRefresh,
    FeedMore {
        cursor: Option<String>,
    },
    NotificationsRefresh,
    NotificationsMore {
        cursor: Option<String>,
    },
    NotificationsMarkOne {
        notification_id: String,
    },
    NotificationsMarkAll,
    CmailRefresh,
    /// Jump to the C-Mail section and start/open a conversation with a specific
    /// user (from a DM notification or a profile).
    OpenCmailWith {
        username: String,
        user_id: Option<String>,
    },
    CmailOpen {
        conversation_id: String,
    },
    CmailLoadOlder {
        conversation_id: String,
        before: Option<i64>,
    },
    CmailStart {
        username: String,
    },
    CmailCompose {
        conversation_id: String,
        draft: String,
    },
    CmailSend {
        conversation_id: String,
        content: String,
    },
    CmailRetry {
        conversation_id: String,
        contents: Vec<String>,
    },
    CmailBackToConversations,
    /// The composer holds an unsent draft: keep the typing flag alive for this
    /// conversation (§ Typing Indicator). Emitted per keystroke; the shell
    /// throttles it to the server's cadence.
    CmailTypingActive {
        conversation_id: String,
    },
    /// The composer emptied or lost focus: withdraw the typing flag now rather
    /// than letting it age out on the other screen.
    CmailTypingIdle {
        conversation_id: String,
    },
    CircRefresh,
    CircOpen {
        room_id: String,
    },
    CircLoadOlder {
        room_id: String,
        before: Option<i64>,
    },
    CircCompose {
        room_id: String,
        draft: String,
    },
    CircSend {
        room_id: String,
        content: String,
    },
    CircRetry {
        room_id: String,
        contents: Vec<String>,
    },
    CircBackToRooms,
    /// Re-read the open room's user list (§ Who's in a room), emitted when the
    /// roster pane is opened.
    CircLoadRoomUsers {
        room_id: String,
    },
    /// Tombstone one of the user's own messages (§ Delete Your Message). The
    /// screen has already run its two-step confirm, so this is not re-prompted.
    CircDeleteMessage {
        room_id: String,
        message_id: String,
    },
    /// Delete one of the reader's own C-Mail messages (v0.9.8).
    CmailDeleteMessage {
        conversation_id: String,
        message_id: String,
    },
    /// Report someone else's message (§ Flag a Message). A `None` reason is a
    /// legitimate report, not a cancel.
    CircFlagMessage {
        room_id: String,
        message_id: String,
        reason: Option<String>,
    },
    /// Hide a handle in this room. There is no mute endpoint: § Commands makes
    /// muting a slash command, so this posts `/mute <username>`.
    CircMuteUser {
        room_id: String,
        username: String,
    },
    SearchRun {
        query: String,
    },
    /// (Re)load the program gallery from the top (v0.8.10 § Browse the Gallery).
    ProgramsReload {
        query: Box<cs_api::ProgramQuery>,
    },
    ProgramsMore {
        query: Box<cs_api::ProgramQuery>,
        before: String,
    },
    ProgramSourceLoad {
        program_id: String,
        release: Option<u32>,
    },
    /// Read `source_path` off disk, then publish it (§ Publish). The read
    /// happens in the background task, not on the UI thread: the ceilings run
    /// to megabytes.
    ProgramPublish {
        name: String,
        description: String,
        runtime: cs_api::Runtime,
        note: Option<String>,
        source_path: String,
    },
    ProgramRecall {
        program_id: String,
        purge: bool,
    },
    /// Write the open program source to a local file.
    ProgramSourceSave {
        path: String,
        bytes: Vec<u8>,
    },
    BookmarksRefresh,
    BookmarksMore {
        cursor: Option<String>,
    },
    BookmarkRemove {
        bookmark_id: String,
    },
    TopicsRefresh,
    TopicOpen {
        slug: String,
    },
    ToggleTopicFollow {
        slug: String,
    },
    ToggleTopicMute {
        slug: String,
    },
    TopicFeedRefresh {
        slug: String,
    },
    TopicFeedMore {
        slug: String,
        cursor: Option<String>,
    },
    PostDetailRefreshReplies {
        post_id: String,
    },
    /// Fetch whatever images the open post now shows: after `v` reveals a post
    /// behind its content warning, nothing of which was fetched while masked.
    PostDetailFetchImages,
    PostDetailMoreReplies {
        post_id: String,
        cursor: Option<String>,
    },
    /// Open a post named by its author and slug (an event notification's deep
    /// link, v0.9.8).
    OpenPostDetailBySlug {
        username: String,
        slug: String,
    },
    OpenPostDetailById {
        post_id: String,
        highlight_reply_id: Option<String>,
    },
    PopScreen,
    ProfileSelectTab {
        tab: ProfileTab,
        username: String,
        user_id: Option<String>,
    },
    ProfileLoadMore {
        tab: ProfileTab,
        username: String,
        user_id: Option<String>,
        cursor: Option<String>,
    },
    ProfileRefresh {
        tab: ProfileTab,
        username: String,
        user_id: Option<String>,
    },
    ProfileToggleFollow {
        user_id: String,
        follow_id: Option<String>,
    },
    ProfileOpenUser {
        username: String,
    },
    OpenEditProfile,
    SubmitEditProfile {
        update: Box<ProfileUpdate>,
    },
    PinPost {
        post_id: String,
        pin: bool,
    },
    StartComposeEntry,
    OpenUrl {
        url: String,
    },
    /// `p` pressed on a screen: start/switch/toggle based on the focused track.
    /// The other player controls (pause/stop/volume) are handled inline in the
    /// global key block, not as actions, since they don't touch a screen.
    PlayPressed {
        track: Option<super::audio::JukeboxTrack>,
    },
    BookmarkPost {
        post_id: String,
    },
    BookmarkReply {
        reply_id: String,
    },
    /// Watch (`watch == true`) or unwatch the given thread.
    SetThreadWatch {
        post_id: String,
        watch: bool,
    },
    /// Attend (`attend == true`) or stop attending a post's event (v0.9.8).
    SetAttending {
        post_id: String,
        attend: bool,
    },
    /// Load a page of a post's attendees (v0.9.8).
    LoadAttendees {
        post_id: String,
        cursor: Option<String>,
    },
    StartComposeReply {
        post_id: String,
        parent_reply_id: Option<String>,
        prefill: String,
    },
    StartComposeNote,
    StartEditNote {
        note_id: String,
        prefill: String,
        topics: Vec<String>,
    },
    /// Open the edit flow for an entry already on screen (§ Edit Entry). The
    /// fields mirror what `PATCH /v1/posts/:id` accepts; the frozen slug is
    /// deliberately absent, since sending one is a `400`.
    EditEntry {
        post_id: String,
        content: String,
        title: Option<String>,
        topics: Vec<String>,
        is_public: bool,
        is_nsfw: bool,
    },
    /// Open the edit flow for a reply already on screen (§ Edit Reply), where
    /// content is the only editable field.
    EditReply {
        reply_id: String,
        content: String,
    },
    /// Report an entry (§ Flag an Entry). The reason is already trimmed and
    /// capped by the screen's prompt, and `None` is a valid report.
    FlagEntry {
        post_id: String,
        reason: Option<String>,
    },
    /// Report a reply (§ Flag a Reply).
    FlagReply {
        reply_id: String,
        reason: Option<String>,
    },
    /// Nudge another user (§ Poke a User). The budget is 1/hour and 8/day
    /// across every user, so this is warned about before it is attempted.
    PokeUser {
        username: String,
    },
    ComposeSubmit,
    ComposeReEdit,
    /// Built-in editor: Ctrl+D accepted the body.
    EditorSave,
    /// Built-in editor: Esc/Ctrl+C discarded.
    EditorCancel,
    DeleteEntry {
        post_id: String,
    },
    JournalRefresh,
    JournalMore {
        cursor: Option<String>,
    },
    JournalMoreRevisions {
        note_id: String,
        cursor: String,
    },
    JournalShowRevisions {
        note_id: String,
    },
    DeleteNote {
        note_id: String,
    },
    SettingsSubmit {
        update: Box<SettingsUpdate>,
    },
    GuildsRefresh,
    GuildsMore {
        cursor: Option<String>,
    },
    GuildOpen {
        slug: String,
    },
    GuildRefresh {
        slug: String,
        tab: GuildTab,
    },
    GuildLoadMore {
        slug: String,
        tab: GuildTab,
        cursor: Option<String>,
    },
    GuildSelectTab {
        slug: String,
        tab: GuildTab,
    },
    GuildJoin {
        slug: String,
    },
    /// Hand the profile badge to this guild (§ Change Your Guild Badge). The
    /// screen has already run its `y` confirm, so this is not re-prompted.
    GuildPromote {
        slug: String,
    },
    GuildLeave {
        slug: String,
    },
    GuildComposeThread {
        slug: String,
    },
}

/// What a dead session interrupted. See [`App::apply_pending_logout`].
struct Drafts {
    email: String,
    /// The open ones, bottom first.
    open: Vec<Screen>,
    unsent: Vec<Screen>,
}

pub struct App {
    client: Client,
    theme: Theme,
    theme_kind: ThemeKind,
    /// User-defined palette from `config.toml`, if any. Enables the `Custom`
    /// theme in the cycle and resolves `ThemeKind::Custom`.
    custom_theme: Option<Theme>,
    screen: Screen,
    back_stack: Vec<Screen>,
    current_root: Option<RootKind>,
    /// The unread-notification total behind the tab-bar badge (v0.8.6 § Unread
    /// Count). Kept as the whole struct so the badge can render "99+" for a
    /// count the server capped, which a bare number cannot distinguish from an
    /// inbox of exactly 100.
    unread_count: UnreadCount,
    cmail_unread_count: u32,
    should_quit: bool,
    bg_tx: BgSender,
    bg_rx: BgReceiver,
    /// Open overlay menu, if any (triggered by Esc).
    menu: Option<MenuOverlay>,
    /// The `?` help overlay, when shown. It owns a scroll position, so it is a
    /// value rather than a flag.
    help: Option<HelpOverlay>,
    /// Terminal image protocol picker, if the terminal supports graphics.
    /// `None` disables image rendering (the text placeholder is shown instead).
    picker: Option<Picker>,
    /// Runtime gate for inline image rendering, toggled with `i`. Starts on.
    /// Turning it off forces a screen clear and suppresses both fetching and
    /// drawing — the escape hatch when a terminal over-reports its graphics
    /// support and an image post renders as a screenful of garbage. Independent
    /// of `picker`: effective rendering needs `picker.is_some() && images_on`.
    images_on: bool,
    /// Email cached for re-displaying on the login screen after logout.
    last_email: String,
    /// Whether the last network attempt hit a transport error (no server
    /// reachable). Surfaced as a tab-bar marker; cleared once any call reaches
    /// the server again (heartbeat poll or a server-origin response).
    offline: bool,
    /// Active transient toast (currently the rate-limit countdown), if any.
    toast: Option<Toast>,
    /// Set when a background call proves the session is dead; the run loop
    /// performs the (async) logout and seeds this reason on the login screen.
    pending_logout: Option<String>,
    /// Wakes the unread-count poller early when we go offline, so the offline
    /// marker clears promptly once the connection returns (instead of waiting
    /// out the poller's current sleep).
    offline_notify: Arc<Notify>,
    /// The same for the C-Mail poller. One shared `Notify` woke only one of
    /// the two.
    cmail_notify: Arc<Notify>,
    /// The background tasks of the current sign-in: the two unread pollers,
    /// the unread stream and the feed refresh. Stopped at logout and started
    /// afresh by the next login, since the stream subscribes to one account.
    session_tasks: Vec<tokio::task::AbortHandle>,
    /// Bumped by every navigation, and by every request to open a post. See
    /// [`BgEvent::OpenPostDetail`].
    nav: u64,
    /// Forms the reader left while they were being sent. A refusal must not
    /// take the text with it, so they wait here for the answer.
    unsent: Vec<Screen>,
    /// What was being written when the session ended by itself, kept for the
    /// same account's next sign-in.
    drafts: Option<Drafts>,
    /// Image downloads under way, for [`Self::image_slots`].
    images_in_flight: Cell<usize>,
    /// True while the Feed is the active screen — gates the background feed
    /// poller so it only fetches while the user is actually viewing the feed.
    feed_active: Arc<AtomicBool>,
    /// Generation counter for the live RTDB C-Mail message stream (mirrors
    /// `topics_epoch`): bumped whenever a conversation is opened or left, so the
    /// prior conversation's stream aborts and any late events it emits are
    /// discarded instead of leaking into the newly-open thread.
    cmail_stream_epoch: Arc<AtomicU64>,
    /// A mark-read already scheduled for the open conversation, so a lively
    /// thread costs one `POST /read` per [`CMAIL_READ_DEBOUNCE`] rather than
    /// one per message.
    cmail_read_due: Option<u64>,
    /// The conversation that received mail while another screen covered it,
    /// marked read when the reader returns to it.
    cmail_arrived_covered: Option<String>,
    /// Generation counter for the live cIRC room stream (mirrors
    /// `cmail_stream_epoch`). It also governs the room's presence stream and
    /// its heartbeat, so leaving the room stops all four tasks at once.
    circ_stream_epoch: Arc<AtomicU64>,
    /// The cIRC room left running while the reader is on another tab.
    ///
    /// `goto_root` used to drop the whole screen, which is why leaving the tab
    /// meant leaving the room. Parking it keeps its history, its composer draft
    /// and its image caches, so coming back resumes rather than reloads.
    parked_circ: Option<Box<CircScreen>>,
    /// The room whose background tasks are alive, whether or not it is on
    /// screen. Tracked separately from the visible screen so the polite
    /// `DELETE .../presence` still knows what to leave on quit.
    live_circ_room: Option<String>,
    /// Messages that arrived in the parked room since the reader looked away.
    circ_unread: usize,
    /// The image shown full screen, as `(url, bytes)`, or `None`.
    ///
    /// Holds its own bytes rather than a reference into a screen's cache, so
    /// the modal survives the screen changing underneath it and cannot be left
    /// pointing at a dropped room.
    image_modal: Option<(String, Vec<u8>)>,
    /// The modal's encoded protocol and the box it was built for.
    image_modal_proto: RefCell<Option<(Option<Protocol>, Size)>>,
    /// A deep-linked room slug waiting for the room list to arrive.
    pending_circ_room: Option<String>,
    /// Where `Esc` should return to from a deep-linked room, when it was not
    /// reached through the tab bar.
    circ_return_to: Option<RootKind>,
    /// Wall-clock ms of the last thing heard on the open conversation's SSE
    /// stream. Same contract as [`Self::circ_stream_live_ms`].
    cmail_stream_live_ms: Arc<AtomicI64>,
    /// Wall-clock ms of the last thing heard on the open room's SSE stream,
    /// keepalives included. `0` means "nothing yet". Read by the REST poll to
    /// decide whether it is a safety net or the delivery mechanism.
    circ_stream_live_ms: Arc<AtomicI64>,
    /// Milliseconds since the Unix epoch of the user's last keystroke while a
    /// cIRC room is in play, published with every presence heartbeat
    /// (§ Announce Your Presence). Shared with the heartbeat task, which reads
    /// it at each beat rather than being told about every key.
    circ_activity_ms: Arc<AtomicI64>,
    /// Poked whenever `circ_activity_ms` moves, so the heartbeat task can send
    /// the extra beat the spec asks for the moment the user wakes up.
    circ_activity_notify: Arc<Notify>,
    /// The signed-in account's user id, taken from the RTDB uid inside the id
    /// token. It tells the cIRC screen which messages are the user's own, which
    /// is what keeps `d` off other people's and `F` off theirs.
    viewer_user_id: Option<String>,
    /// Outbound C-Mail typing-flag bookkeeping (§ Typing Indicator).
    typing: TypingPublisher,
    /// Set once the server has answered an authenticated call with
    /// `403 EMAIL_NOT_VERIFIED` (§ Access). It arms the resend chord and is
    /// cleared by the next call that gets through, which is what a verified
    /// address looks like from here.
    email_unverified: bool,
    /// Whether at least one C-Mail unread poll has landed. Gates the "new mail"
    /// toast so pre-existing unread at launch is silent — only a later rise
    /// announces genuinely-new mail.
    cmail_unread_initialized: bool,
    /// When set, the input reader thread stops touching crossterm so an external
    /// `$EDITOR` owns the terminal exclusively (otherwise the reader steals the
    /// editor's keystrokes, which then replay onto the TUI when it exits).
    input_paused: Arc<AtomicBool>,
    /// Request a full repaint on the next frame. Set after an external editor
    /// re-enters the alternate screen, since ratatui's diff renderer would
    /// otherwise skip cells (e.g. the background fill) it believes unchanged,
    /// leaving the editor's blank screen showing through.
    force_clear: bool,
    /// The cells the menu, help and toast overlays covered in the last frame
    /// drawn. See [`Self::note_overlays`].
    overlay_rects: Vec<Rect>,
    /// Session cache of the signed-in account's own guilds (v0.8.6 § List a
    /// User's Guilds): the badge guild plus any apprenticeships, at most six
    /// rows. Read once at login and again after every membership write, and
    /// handed to each guild screen as it opens, so the join/promote/leave
    /// prompts can name the badge guild and count the apprenticeships without
    /// spending a read per guild the user browses. `None` until the first read
    /// lands, which the screens treat as "unknown" rather than "none".
    own_guilds: Option<Vec<UserGuild>>,
    /// Session cache of the topics list, warmed in the background from login by
    /// a gentle paginated fill (the topics section can run to thousands, so we
    /// trickle them in rather than blocking a search on loading every page). The
    /// topics screen is a pure view over this; search filters it.
    topics_cache: Vec<Topic>,
    /// Whether the background warm-up has loaded every topic.
    topics_complete: bool,
    /// Bumped on refresh to invalidate the in-flight warm-up task (its remaining
    /// pages are discarded by epoch check) before a fresh one starts.
    topics_epoch: Arc<AtomicU64>,
    /// A published release newer than this binary, once the daily check has
    /// found one. Purely informational: nothing is ever downloaded, the user is
    /// shown a version and a link and decides for themselves.
    update_available: Option<crate::update::Release>,
    /// Generation counter for the notifications query (mirrors `topics_epoch`),
    /// bumped every time a fresh query starts: the initial load, `r`, and the
    /// `f`/`t` filter keys.
    ///
    /// v0.8.6 filters muted and switched-off types server-side, so a page can
    /// come back short or empty while more results exist, and the shell chases
    /// the next page automatically. That chase can still be in flight when the
    /// reader changes the filter, which is exactly when they reach for it. The
    /// epoch lets a late page from the old query be dropped instead of appended
    /// under the new filter's heading, taking the old cursor with it.
    notifications_epoch: Arc<AtomicU64>,
    /// Generation for program-gallery queries, for the same reason
    /// `notifications_epoch` exists: `m`, `t` and `r` each start a new query
    /// while the previous one may still be in flight, and a superseded page
    /// would otherwise be appended to the new query's list and hand it the old
    /// query's cursor.
    programs_epoch: Arc<AtomicU64>,
    /// Generation counter for the unread-notification count.
    ///
    /// Bumped whenever the count is changed locally (an optimistic
    /// mark-read). A poll issued BEFORE that change can otherwise land
    /// after the corrective re-read and restore the stale badge until the
    /// next poll interval, which is exactly the flicker the old delayed
    /// resync existed to avoid.
    unread_epoch: Arc<AtomicU64>,
    /// The user's followed / muted topic slugs (from settings), used for the
    /// topics-list markers and the follow/mute toggles. Loaded lazily the first
    /// time the topics section is opened.
    topic_follows: Vec<String>,
    topic_mutes: Vec<String>,
    /// True once we've fetched the follow/mute prefs (reset to retry on failure).
    topic_prefs_loaded: bool,
    /// Whether they have arrived. A toggle before that would PATCH a list of
    /// one over the account's whole list.
    topic_prefs_known: bool,
    /// The account's "default new posts to public". Private until it is known.
    public_by_default: bool,
    /// A save is out. The next one waits for it, or two could land in the
    /// wrong order and store the older list.
    topic_prefs_saving: bool,
    /// Whether the follows and the mutes changed since the last save.
    topic_prefs_unsaved: (bool, bool),
    /// Bumped at logout. A prefs load carries the value it started under, so
    /// one still in flight from the previous account is dropped rather than
    /// landing as the next account's lists.
    topic_prefs_epoch: u64,
    /// What the terminal can render (truecolor / 256 / NO_COLOR), detected once
    /// at startup; every resolved theme is adapted to it.
    color_mode: ColorMode,
    /// The currently playing jukebox track (mpv background player), if any.
    /// Drives the now-playing bar and the playback control keys.
    now_playing: Option<super::player::Handle>,
    /// Memoized `mpv --version` probe: `None` until the first play attempt, then
    /// the cached answer. Keeps tests and non-music sessions from spawning mpv.
    mpv_available: Option<bool>,
    /// Memoized yt-dlp/youtube-dl probe (mpv needs one for YouTube URLs).
    ytdlp_available: Option<bool>,
    /// Generation counter for playback; each new track gets a fresh token so a
    /// previous track's exit can't clear the bar for the current one.
    next_play_token: u64,
    /// Volume carried across tracks (0..=130), updated by the volume keys.
    player_volume: i64,
    /// Shuffle mode (`S`): when the current track ends naturally, play a random
    /// jukebox post instead of stopping. Session-scoped, like the volume.
    shuffle: bool,
    /// Candidate tracks for shuffle plus the refill bookkeeping (in-flight
    /// flag, feed cursor, play-on-arrival latch).
    shuffle_pool: ShufflePool,
    /// Consecutive shuffled tracks that ended without ever reporting progress —
    /// almost always failed URL resolution. Breaker that turns shuffle off
    /// rather than spinning mpv through an endless run of dead tracks.
    shuffle_suspect_ends: u8,
    /// Generation counter for the shuffle refill walk (mirrors `topics_epoch`):
    /// bumped on logout and on shuffle-off so a superseded walk aborts and its
    /// result event is dropped instead of mutating the reset pool.
    shuffle_epoch: Arc<AtomicU64>,
    /// Tracks in the order they actually played (manual picks and shuffled
    /// alike), capped at [`PLAY_HISTORY_CAP`]. `<` / `>` navigate it;
    /// `play_history_pos` is the index of the current (or latest) track.
    play_history: Vec<super::audio::JukeboxTrack>,
    play_history_pos: usize,
}

/// The background override for the active `background_mode`, given the palette's
/// own background. `None` leaves it alone; `Some(Reset)` lets the terminal's
/// transparency show through; `Some(Black)` forces a solid backdrop for a theme
/// that would otherwise be transparent (an already-opaque theme is left as-is).
fn background_override(base_bg: ratatui::style::Color) -> Option<ratatui::style::Color> {
    use ratatui::style::Color;
    match crate::config::get().background_mode {
        crate::config::BackgroundMode::Theme => None,
        crate::config::BackgroundMode::Transparent => Some(Color::Reset),
        crate::config::BackgroundMode::Opaque => (base_bg == Color::Reset).then_some(Color::Black),
    }
}

/// Resolve a theme kind to its concrete palette, apply the `background_mode`
/// override, then adapt to the terminal's color capability. Shared by startup
/// ([`App::with_theme`]) and runtime theme-cycling ([`App::resolve_theme`]) so
/// the transparency preference applies in both.
fn build_theme(kind: ThemeKind, custom: Option<&Theme>, color_mode: ColorMode) -> Theme {
    let base = match kind {
        ThemeKind::Custom => custom.cloned().unwrap_or_else(Theme::cyber),
        k => k.theme(),
    };
    let bg = background_override(base.background);
    base.with_background(bg).adapt(color_mode)
}

impl App {
    pub fn with_theme(
        client: Client,
        prefill_email: String,
        theme_kind: ThemeKind,
        custom_theme: Option<Theme>,
    ) -> Self {
        let (bg_tx, bg_rx) = bg_channel();
        let last_email = prefill_email.clone();
        let color_mode = ColorMode::detect();
        let theme = build_theme(theme_kind, custom_theme.as_ref(), color_mode);
        Self {
            client,
            theme,
            theme_kind,
            custom_theme,
            screen: Screen::Login(LoginScreen::new(prefill_email)),
            back_stack: Vec::new(),
            current_root: None,
            unread_count: UnreadCount::default(),
            cmail_unread_count: 0,
            should_quit: false,
            bg_tx,
            bg_rx,
            menu: None,
            help: None,
            picker: None,
            images_on: true,
            last_email,
            offline: false,
            toast: None,
            pending_logout: None,
            offline_notify: Arc::new(Notify::new()),
            cmail_notify: Arc::new(Notify::new()),
            session_tasks: Vec::new(),
            nav: 0,
            unsent: Vec::new(),
            drafts: None,
            images_in_flight: Cell::new(0),
            feed_active: Arc::new(AtomicBool::new(false)),
            cmail_stream_epoch: Arc::new(AtomicU64::new(0)),
            cmail_read_due: None,
            cmail_arrived_covered: None,
            circ_stream_epoch: Arc::new(AtomicU64::new(0)),
            parked_circ: None,
            live_circ_room: None,
            circ_unread: 0,
            image_modal: None,
            image_modal_proto: RefCell::new(None),
            pending_circ_room: None,
            circ_return_to: None,
            circ_stream_live_ms: Arc::new(AtomicI64::new(0)),
            cmail_stream_live_ms: Arc::new(AtomicI64::new(0)),
            circ_activity_ms: Arc::new(AtomicI64::new(0)),
            circ_activity_notify: Arc::new(Notify::new()),
            viewer_user_id: None,
            typing: TypingPublisher::default(),
            email_unverified: false,
            cmail_unread_initialized: false,
            input_paused: Arc::new(AtomicBool::new(false)),
            force_clear: false,
            overlay_rects: Vec::new(),
            own_guilds: None,
            topics_cache: Vec::new(),
            topics_complete: false,
            topics_epoch: Arc::new(AtomicU64::new(0)),
            notifications_epoch: Arc::new(AtomicU64::new(0)),
            programs_epoch: Arc::new(AtomicU64::new(0)),
            unread_epoch: Arc::new(AtomicU64::new(0)),
            update_available: None,
            topic_follows: Vec::new(),
            topic_mutes: Vec::new(),
            topic_prefs_loaded: false,
            topic_prefs_known: false,
            public_by_default: false,
            topic_prefs_saving: false,
            topic_prefs_unsaved: (false, false),
            topic_prefs_epoch: 0,
            color_mode,
            now_playing: None,
            mpv_available: None,
            ytdlp_available: None,
            next_play_token: 0,
            player_volume: crate::config::get().audio_volume,
            shuffle: false,
            shuffle_pool: {
                let mut pool = ShufflePool::new();
                pool.set_genre(crate::config::get().shuffle_genre.clone());
                pool
            },
            shuffle_suspect_ends: 0,
            shuffle_epoch: Arc::new(AtomicU64::new(0)),
            play_history: Vec::new(),
            play_history_pos: 0,
        }
    }

    /// Install the terminal image picker (detected at startup). `None` leaves
    /// image rendering disabled.
    /// Show `msg` as a warning toast on the first frame (a config problem the
    /// reader should know about before anything else).
    pub fn warn_at_startup(&mut self, msg: String) {
        self.toast = Some(Toast::warning(msg));
    }

    pub fn set_image_picker(&mut self, picker: Option<Picker>) {
        self.picker = picker;
    }

    /// Toggle inline image rendering at runtime (the `i` key). Forces a full
    /// terminal clear so a mis-rendered image (raw graphics-protocol bytes from a
    /// terminal that over-reported its support) is wiped immediately. When
    /// re-enabling, kick fetches for any post-detail images that never loaded
    /// (the post was opened while images were off) so they appear without
    /// reopening it.
    fn toggle_images(&mut self) {
        self.images_on = !self.images_on;
        self.force_clear = true;
        self.ensure_detail_images_fetched();
        self.ensure_circ_images_fetched();
        self.ensure_cmail_images_fetched();
        self.ensure_feed_images_fetched();
    }

    /// Fetch pictures for whichever screen is on top.
    ///
    /// Cheap to call often: a screen hands out each URL once. Nothing is
    /// downloaded with images off, or on a terminal that cannot draw them.
    fn ensure_images_fetched(&self) {
        self.ensure_feed_images_fetched();
        self.ensure_cmail_images_fetched();
        self.ensure_circ_images_fetched();
        self.ensure_detail_images_fetched();
    }

    /// How many more downloads may start now. A room full of pictures used to
    /// launch one HTTPS request per URL, all at once; each that lands asks for
    /// the next ones (see [`BgEvent::ImageFetched`]).
    fn image_slots(&self) -> usize {
        if !self.images_on || self.picker.is_none() {
            return 0;
        }
        MAX_IMAGE_FETCHES_AT_ONCE.saturating_sub(self.images_in_flight.get())
    }

    fn ensure_feed_images_fetched(&self) {
        let Screen::Feed(s) = &self.screen else {
            return;
        };
        for url in s.image_urls_to_fetch(self.image_slots()) {
            self.spawn_fetch_image(ImageOwner::Feed, url);
        }
    }

    fn ensure_cmail_images_fetched(&self) {
        let Screen::Cmail(s) = &self.screen else {
            return;
        };
        let Some(id) = s.open_conversation_id().map(str::to_string) else {
            return;
        };
        for url in s.image_urls_to_fetch(&id, self.image_slots()) {
            self.spawn_fetch_image(ImageOwner::CmailConversation(id.clone()), url);
        }
    }

    fn ensure_circ_images_fetched(&self) {
        let Screen::Circ(s) = &self.screen else {
            return;
        };
        let Some(room_id) = s.open_room_id().map(str::to_string) else {
            return;
        };
        for url in s.image_urls_to_fetch(&room_id, self.image_slots()) {
            self.spawn_fetch_image(ImageOwner::CircRoom(room_id.clone()), url);
        }
    }

    /// The post's own picture and each loaded reply's.
    fn ensure_detail_images_fetched(&self) {
        let Screen::PostDetail(s) = &self.screen else {
            return;
        };
        for url in s.image_urls_to_fetch(self.image_slots()) {
            self.spawn_fetch_image(ImageOwner::Post(s.entry.post_id.clone()), url);
        }
    }

    /// Skip the login screen — used when a valid session was restored at launch.
    pub fn enter_feed_initial(&mut self) {
        // Seed shuffle from config at session start (re-login included, since
        // logout disarms it). Armed only — playback still needs a first track
        // started by hand; chaining takes over from there.
        self.shuffle = crate::config::get().shuffle;
        // Learn who we are before any room is opened, so `d` is offered on the
        // user's own cIRC messages and `F` only on everyone else's.
        self.spawn_viewer_identity();
        // Which guilds this account is in, so the first guild it opens already
        // knows what a join or a promote there would actually do.
        self.spawn_own_guilds();
        self.goto_root(crate::config::get().start_section);
        self.stop_session_tasks();
        self.session_tasks = vec![
            self.spawn_unread_count_poller(),
            self.spawn_cmail_unread_poller(),
            self.spawn_cmail_conversations_stream(),
        ];
        if crate::config::get().feed_autorefresh {
            self.session_tasks.push(self.spawn_feed_head_poller());
        }
        // The pollers let the first render land before their first tick, so
        // without these the badges would stay blank for that long.
        self.spawn_unread_count_once();
        self.spawn_cmail_unread_once();
        self.spawn_topics_prefetch();
        self.restore_drafts();
    }

    fn stop_session_tasks(&mut self) {
        for task in self.session_tasks.drain(..) {
            task.abort();
        }
    }

    /// Put back what the last session was writing when it died, if this is the
    /// same account.
    fn restore_drafts(&mut self) {
        let Some(drafts) = self.drafts.take() else {
            return;
        };
        if !drafts
            .email
            .trim()
            .eq_ignore_ascii_case(self.last_email.trim())
        {
            return;
        }
        self.unsent = drafts.unsent;
        if !drafts.open.is_empty() {
            self.toast = Some(Toast::confirmation("your draft is back"));
        }
        for screen in drafts.open {
            self.push_screen(screen);
        }
    }

    /// Run until the user quits. Hands back the newer release the update check
    /// found, if any, so the caller can mention it once the terminal is back to
    /// normal and the line will stay in the scrollback.
    pub async fn run(
        mut self,
        mut terminal: DefaultTerminal,
    ) -> Result<Option<crate::update::Release>> {
        // Kicked off before the first draw but never awaited, so a slow or dead
        // network cannot delay startup by a single frame.
        self.spawn_update_check();

        // 1s heartbeat that only fires while a toast is up (see the guarded
        // select arm); it animates the countdown without waking an idle TUI.
        let mut ticker = tokio::time::interval(Duration::from_secs(1));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        // The animation clock is separate and much faster, and its `select!`
        // branch is disabled unless something on screen actually animates. A
        // disabled branch is never polled, so an ordinary session takes no
        // extra wakeups at all: the cost lands only on a reader who turned
        // `animate_styles` on *and* is looking at an animated message.
        let mut anim = tokio::time::interval(super::styles::anim_tick());
        anim.set_missed_tick_behavior(MissedTickBehavior::Delay);

        // One long-lived input reader feeding a channel. The previous approach
        // spawned a fresh `spawn_blocking(event::read)` per select! iteration;
        // because a blocking read can't be cancelled, every time a background
        // event won the select! it orphaned a thread still parked in
        // `event::read()` that then swallowed the next keystroke — the ~2s
        // "unresponsive on startup / after an action" lag (marking a
        // notification read fires two bg events, orphaning two readers). A
        // single reader has nothing to orphan; events queue in the channel and
        // are drained below.
        //
        // The reader uses `poll` + a pause flag rather than a bare blocking
        // `read()` so that while an external `$EDITOR` owns the terminal it makes
        // NO crossterm calls — otherwise it competes with the editor for stdin,
        // dropping the editor's keystrokes and replaying them onto the TUI on
        // exit.
        let (input_tx, mut input_rx) = mpsc::unbounded_channel::<Event>();
        let input_paused = self.input_paused.clone();
        std::thread::spawn(move || loop {
            if input_paused.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            match event::poll(Duration::from_millis(50)) {
                Ok(true) => {
                    // An editor may have grabbed the terminal between the poll
                    // and now — leave the pending event for it.
                    if input_paused.load(Ordering::SeqCst) {
                        continue;
                    }
                    match event::read() {
                        Ok(ev) => {
                            if input_tx.send(ev).is_err() {
                                break; // run loop gone
                            }
                        }
                        Err(_) => break,
                    }
                }
                Ok(false) => {} // poll timeout — loop and re-check the pause flag
                Err(_) => break,
            }
        });

        let terminated = terminated();
        tokio::pin!(terminated);

        terminal.draw(|f| self.render(f)).context("terminal draw")?;
        while !self.should_quit {
            tokio::select! {
                // Killed or hung up on: leave as `q` does, or the user goes on
                // showing as online and the player keeps playing. Straight out,
                // since after a hangup there is no terminal left to draw on.
                () = &mut terminated => break,
                maybe_ev = input_rx.recv() => {
                    match maybe_ev {
                        Some(ev) => {
                            // Drain the whole burst (focus events, capability
                            // replies) before redrawing, so a flurry costs one
                            // render, not one per event; then collapse repeated
                            // wheel events (see `coalesce_scroll`).
                            let mut batch = vec![ev];
                            while let Ok(next) = input_rx.try_recv() {
                                batch.push(next);
                            }
                            for ev in coalesce_scroll(batch) {
                                self.handle_terminal_event(ev).await;
                                if self.should_quit {
                                    break;
                                }
                            }
                        }
                        None => self.should_quit = true, // reader thread ended
                    }
                }
                Some(bg) = self.bg_rx.recv() => {
                    self.handle_bg_event(bg);
                }
                _ = ticker.tick(), if self.needs_tick() => {
                    self.on_tick();
                }
                _ = anim.tick(), if self.needs_anim_tick() => {
                    if let Screen::Circ(s) = &mut self.screen {
                        s.tick_animation();
                    }
                }
            }
            // A background call may have proven the session dead; logging out
            // needs an await, so it happens here rather than in the sync bg
            // handler.
            self.apply_pending_logout().await;
            let size = terminal.size().context("terminal size")?;
            self.note_overlays(Rect::new(0, 0, size.width, size.height));
            if self.force_clear {
                terminal.clear().context("terminal clear")?;
                self.force_clear = false;
            }
            // Gate the background feed poller: it only fetches while the feed is
            // the screen on top.
            self.feed_active
                .store(matches!(self.screen, Screen::Feed(_)), Ordering::Relaxed);
            terminal.draw(|f| self.render(f)).context("terminal draw")?;
        }
        // Quitting withdraws what we publish about the user, bounded so a
        // wedged connection can never hold the client open.
        self.broadcast_teardown().await;
        Ok(self.update_available.take())
    }

    /// Whether the animation clock should be running.
    ///
    /// Only for the visible cIRC screen: a parked room animating in the
    /// background would be redrawing something nobody can see.
    fn needs_anim_tick(&self) -> bool {
        matches!(&self.screen, Screen::Circ(s) if s.wants_animation())
    }

    /// Whether the 1s heartbeat is worth running. It animates the toast
    /// countdown, and it is also the clock the C-Mail typing indicator needs:
    /// a flag going stale produces no event to react to, so the row only comes
    /// down if something re-renders (§ Typing Indicator).
    fn needs_tick(&self) -> bool {
        self.toast.is_some()
            // A published typing flag has to keep the clock running even when
            // the conversation is no longer the visible screen. Pushing search
            // (or a profile) over an open conversation used to stop the tick,
            // and the tick is the only thing that sends the DELETE, so
            // "…is typing" sat on the other person's screen until it aged out
            // (§ Typing Indicator asks for it to clear when the input goes
            // idle, not for it to be left to expire).
            || self.typing.published.is_some()
            || matches!(&self.screen, Screen::Cmail(s) if matches!(
                s.mode,
                super::cmail::CmailMode::Conversation { .. }
            ))
    }

    /// One heartbeat: expire a finished toast, then keep the outbound typing
    /// flag honest.
    fn on_tick(&mut self) {
        self.tick_toast();
        self.drive_cmail_typing();
    }

    fn render(&self, frame: &mut ratatui::Frame<'_>) {
        let full_area = frame.area();

        // Paint a uniform backdrop first so `background_mode` is authoritative.
        // `self.theme.background` already encodes the mode (Reset → let the
        // terminal's transparency show through; an opaque color → solid backdrop;
        // otherwise the palette's own background). Without this, only cells that a
        // widget paints with `base()` get the theme background, so a translucent
        // terminal shows through everywhere else regardless of theme.
        frame.render_widget(
            ratatui::widgets::Block::default()
                .style(ratatui::style::Style::default().bg(self.theme.background)),
            full_area,
        );

        if self.screen.is_login() {
            if let Screen::Login(s) = &self.screen {
                s.render(frame, full_area, &self.theme);
            }
        } else {
            // Reserve a bottom row for the now-playing bar while a track is
            // loaded — or while shuffle is hunting for one, so the armed mode
            // is never invisible (music starting with no on-screen cue is the
            // surprise we want to avoid).
            let playing =
                self.now_playing.is_some() || (self.shuffle && self.shuffle_pool.pending_play);
            let mut constraints = vec![Constraint::Length(1), Constraint::Min(1)];
            if playing {
                constraints.push(Constraint::Length(1));
            }
            let layout = Layout::default()
                .direction(Direction::Vertical)
                .constraints(constraints)
                .split(full_area);
            let tab_area = layout[0];
            let screen_area = layout[1];

            // Show the root-of-current-stack in the tab bar (defaulting to Feed
            // if we somehow arrive here without one set).
            let current = self.current_root.unwrap_or(RootKind::Feed);
            render_tab_bar(
                frame,
                tab_area,
                TabBarStatus {
                    circ_unread_count: self.circ_unread,
                    current,
                    unread_count: self.unread_count,
                    cmail_unread_count: self.cmail_unread_count,
                    can_go_back: !self.back_stack.is_empty(),
                    offline: self.offline,
                    update: self.update_available.as_ref().map(|r| r.version.as_str()),
                },
                &self.theme,
            );

            match &self.screen {
                Screen::Login(s) => s.render(frame, screen_area, &self.theme),
                Screen::Feed(s) => s.render(
                    frame,
                    screen_area,
                    &self.theme,
                    self.picker.as_ref().filter(|_| self.images_on),
                ),
                Screen::Notifications(s) => s.render(frame, screen_area, &self.theme),
                Screen::Cmail(s) => s.render(
                    frame,
                    screen_area,
                    &self.theme,
                    self.picker.as_ref().filter(|_| self.images_on),
                ),
                Screen::Circ(s) => s.render(
                    frame,
                    screen_area,
                    &self.theme,
                    // One gate, same as post detail: the `i` toggle and the
                    // config both flow through `images_on`.
                    self.picker.as_ref().filter(|_| self.images_on),
                ),
                Screen::Search(s) => s.render(frame, screen_area, &self.theme),
                Screen::Programs(s) => s.render(frame, screen_area, &self.theme),
                Screen::Bookmarks(s) => s.render(frame, screen_area, &self.theme),
                Screen::Topics(s) => s.render(frame, screen_area, &self.theme),
                Screen::TopicFeed(s) => s.render(frame, screen_area, &self.theme),
                Screen::PostDetail(s) => s.render(
                    frame,
                    screen_area,
                    &self.theme,
                    self.images_on,
                    self.picker.as_ref(),
                ),
                Screen::Profile(s) => s.render(frame, screen_area, &self.theme),
                Screen::EditProfile(s) => s.render(frame, screen_area, &self.theme),
                Screen::Compose(s) => s.render(frame, screen_area, &self.theme),
                Screen::Editor(s) => s.render(frame, screen_area, &self.theme),
                Screen::Journal(s) => s.render(frame, screen_area, &self.theme),
                Screen::Settings(s) => s.render(frame, screen_area, &self.theme),
                Screen::Guilds(s) => s.render(frame, screen_area, &self.theme),
                Screen::Guild(s) => s.render(frame, screen_area, &self.theme),
            }

            // Now-playing bar in the reserved bottom row (added to `constraints`).
            if let Some(handle) = &self.now_playing {
                super::player::render_bar(frame, layout[2], handle, self.shuffle, &self.theme);
            } else if playing {
                // Shuffle armed with nothing loaded yet (refill in flight).
                super::player::render_search_bar(
                    frame,
                    layout[2],
                    &self.theme,
                    self.shuffle_pool.genre(),
                );
            }
        }

        // Transient toast sits above the screen but below the modal overlays.
        if let Some(toast) = &self.toast {
            super::toast::render(frame, full_area, toast, &self.theme);
        }

        // Overlay menu — always drawn last so it sits on top of ANY screen,
        // including login. (Previously the login branch returned early and
        // skipped this, so opening the menu there left keystrokes routed to an
        // undrawn menu and the UI looked frozen.)
        if let Some(menu) = &self.menu {
            menu.render(frame, full_area, &self.theme);
        }
        if let Some(help) = &self.help {
            help.render(frame, full_area, &self.theme);
        }
        // Above everything, including the menu: it is a deliberate, modal look
        // at one picture, and anything drawn over it would be drawn over pixels
        // rather than over cells.
        self.render_image_modal(frame, full_area);
    }

    /// Whether inline images go out in a graphics protocol, drawn by the
    /// terminal over cells ratatui skips. Halfblocks are ordinary cells.
    fn draws_pixel_images(&self) -> bool {
        self.images_on
            && self.picker.as_ref().is_some_and(|p| {
                p.protocol_type() != ratatui_image::picker::ProtocolType::Halfblocks
            })
    }

    /// The cells the menu, help and toast overlays cover in a frame of `area`,
    /// computed by the same functions that draw them.
    fn overlay_rects_in(&self, area: Rect) -> Vec<Rect> {
        let mut rects = Vec::new();
        if let Some(toast) = &self.toast {
            rects.extend(super::toast::rect(area, toast));
        }
        if let Some(menu) = &self.menu {
            rects.push(menu.card(area));
        }
        if let Some(help) = &self.help {
            rects.extend(help.card(area, &self.theme));
        }
        rects
    }

    /// Ask for a full repaint when an overlay leaves cells it covered, while
    /// anything is drawn into cells ratatui skips.
    ///
    /// ratatui repaints only cells whose contents changed. Two things put their
    /// whole content in one cell and mark the rest "skip": an inline image in a
    /// graphics protocol (kitty, sixel, iTerm2), and an OSC 8 hyperlink. So when
    /// the menu, help or a toast closes over a picture or the tail of a link,
    /// the skipped cells are never redrawn and part of the overlay stays painted
    /// on top. The image modal has the same problem and the same cure.
    ///
    /// Halfblocks images are ordinary cells the diff handles, so they do not
    /// count, and with neither in use nothing is cleared (no flicker spent).
    fn note_overlays(&mut self, area: Rect) {
        let now = self.overlay_rects_in(area);
        if overlay_needs_repaint(
            &self.overlay_rects,
            &now,
            self.draws_pixel_images(),
            crate::config::get().hyperlinks,
        ) {
            self.force_clear = true;
        }
        self.overlay_rects = now;
    }

    /// The bytes of `url`, if a screen has already fetched it and we could
    /// draw it.
    ///
    /// Deliberately only what is *already* cached: opening the modal must be
    /// instant, and a picture that has not been fetched has nothing to show but
    /// a blank rectangle. Those still go to the browser, which is what happened
    /// before this existed.
    fn held_image_bytes(&self, url: &str) -> Option<Vec<u8>> {
        if self.picker.is_none() || !self.images_on {
            return None;
        }
        match &self.screen {
            Screen::Circ(s) => s.held_image_bytes(url),
            Screen::Cmail(s) => s.held_image_bytes(url),
            Screen::Feed(s) => s.held_image_bytes(url),
            _ => None,
        }
    }

    /// Draw the fullscreen image, if one is open.
    ///
    /// Sized to the pane rather than to `image_height`: the whole point of the
    /// modal is to escape the inline band's ceiling. Still `Resize::Fit` and
    /// still never upscaled beyond the box, so a small picture stays small
    /// rather than being smeared across the terminal.
    fn render_image_modal(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let Some((url, bytes)) = &self.image_modal else {
            return;
        };
        let Some(picker) = self.picker.as_ref() else {
            return;
        };
        // Clear the cells underneath, or the screen behind shows through the
        // transparent parts of the picture.
        frame.render_widget(ratatui::widgets::Clear, area);
        let inner = Rect {
            x: area.x,
            y: area.y,
            width: area.width,
            height: area.height.saturating_sub(1),
        };
        let target = Size::new(inner.width, inner.height);
        let mut slot = self.image_modal_proto.borrow_mut();
        let stale = slot.as_ref().is_none_or(|(_, built)| *built != target);
        if stale {
            // A picture that will not decode is remembered as that, or every
            // redraw would try it again.
            let proto = super::images::decode_bounded(bytes).and_then(|img| {
                picker
                    .new_protocol(img, target, Resize::Fit(super::images::filter()))
                    .map_err(|e| e.to_string())
            });
            if let Err(e) = &proto {
                tracing::debug!(error = %e, %url, "modal image encode failed");
            }
            *slot = Some((proto.ok(), target));
        }
        match slot.as_ref() {
            Some((Some(proto), _)) => {
                frame.render_widget(Image::new(proto).allow_clipping(true), inner);
            }
            _ => frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    " this picture could not be drawn",
                    self.theme.muted_style(),
                ))),
                inner,
            ),
        }
        let hint = Line::from(Span::styled(" any key closes ", self.theme.muted_style()));
        frame.render_widget(
            Paragraph::new(hint),
            Rect {
                x: area.x,
                y: area.y.saturating_add(area.height.saturating_sub(1)),
                width: area.width,
                height: 1,
            },
        );
    }

    /// Phase 1 of input handling: map a key on the active screen to an Action.
    /// Only touches the screen it mutates, so it can be unit-tested directly.
    fn route_key(screen: &mut Screen, key: event::KeyEvent) -> Action {
        match screen {
            Screen::Login(s) => match s.handle_key(key) {
                LoginIntent::Submit => Action::LoginSubmit {
                    email: s.email.trim().to_string(),
                    password: s.password.clone(),
                },
                LoginIntent::Quit => Action::Quit,
                LoginIntent::None => Action::None,
            },
            Screen::Feed(s) => match s.handle_key(key) {
                FeedIntent::Quit => Action::Quit,
                FeedIntent::Refresh => Action::FeedRefresh,
                FeedIntent::LoadMore => Action::FeedMore {
                    cursor: s.list.next_cursor.clone(),
                },
                FeedIntent::OpenSelected(post_id) => Action::OpenPostDetailById {
                    post_id,
                    highlight_reply_id: None,
                },
                FeedIntent::Compose => Action::StartComposeEntry,
                FeedIntent::Bookmark(post_id) => Action::BookmarkPost { post_id },
                FeedIntent::PlayJukebox(track) => Action::PlayPressed { track },
                FeedIntent::OpenJukebox(url) => Action::OpenUrl { url },
                FeedIntent::EditEntry {
                    post_id,
                    content,
                    title,
                    topics,
                    is_public,
                    is_nsfw,
                } => Action::EditEntry {
                    post_id,
                    content,
                    title,
                    topics,
                    is_public,
                    is_nsfw,
                },
                FeedIntent::FlagEntry { post_id, reason } => Action::FlagEntry { post_id, reason },
                FeedIntent::None => Action::None,
            },
            Screen::Notifications(s) => match s.handle_key(key) {
                NotificationsIntent::OpenCircRoom { room_slug } => {
                    Action::CircDeepLink { room_slug }
                }
                NotificationsIntent::Quit => Action::Quit,
                NotificationsIntent::Refresh => Action::NotificationsRefresh,
                NotificationsIntent::LoadMore => Action::NotificationsMore {
                    cursor: s.list.next_cursor.clone(),
                },
                NotificationsIntent::ToggleFilter => Action::NotificationsRefresh,
                NotificationsIntent::MarkSelectedRead { notification_id } => {
                    Action::NotificationsMarkOne { notification_id }
                }
                NotificationsIntent::MarkAllRead => Action::NotificationsMarkAll,
                NotificationsIntent::OpenSelected {
                    post_id,
                    highlight_reply_id,
                } => Action::OpenPostDetailById {
                    post_id,
                    highlight_reply_id,
                },
                NotificationsIntent::OpenPostBySlug { username, slug } => {
                    Action::OpenPostDetailBySlug { username, slug }
                }
                NotificationsIntent::OpenCmail { username, user_id } => {
                    Action::OpenCmailWith { username, user_id }
                }
                // A notification that names somebody but gives nothing to read
                // (a new follower, a poke, a graffiti mention). The screen
                // builds this only from `Notification::actor_profile`, so the
                // literal "system" sender never arrives here.
                NotificationsIntent::OpenUser { username } => Action::ProfileOpenUser { username },
                NotificationsIntent::None => Action::None,
            },
            Screen::Cmail(s) => match s.handle_key(key) {
                CmailIntent::Quit => Action::Quit,
                CmailIntent::Warn(msg) => Action::Warn(msg),
                CmailIntent::RefreshConversations => Action::CmailRefresh,
                CmailIntent::OpenConversation { conversation_id } => {
                    Action::CmailOpen { conversation_id }
                }
                CmailIntent::LoadOlder {
                    conversation_id,
                    before,
                } => Action::CmailLoadOlder {
                    conversation_id,
                    before,
                },
                CmailIntent::SubmitNew { username } => Action::CmailStart { username },
                CmailIntent::BackToConversations => Action::CmailBackToConversations,
                CmailIntent::StartCompose {
                    conversation_id,
                    draft,
                } => Action::CmailCompose {
                    conversation_id,
                    draft,
                },
                CmailIntent::SendMessage {
                    conversation_id,
                    content,
                } => Action::CmailSend {
                    conversation_id,
                    content,
                },
                CmailIntent::RetryFailed {
                    conversation_id,
                    contents,
                } => Action::CmailRetry {
                    conversation_id,
                    contents,
                },
                CmailIntent::TypingActive { conversation_id } => {
                    Action::CmailTypingActive { conversation_id }
                }
                CmailIntent::TypingIdle { conversation_id } => {
                    Action::CmailTypingIdle { conversation_id }
                }
                CmailIntent::OpenUrl(url) => Action::OpenUrl { url },
                CmailIntent::PlayJukebox(track) => Action::PlayPressed { track: Some(track) },
                CmailIntent::DeleteMessage {
                    conversation_id,
                    message_id,
                } => Action::CmailDeleteMessage {
                    conversation_id,
                    message_id,
                },
                CmailIntent::StartNew | CmailIntent::CancelInput | CmailIntent::None => {
                    Action::None
                }
            },
            Screen::Circ(s) => match s.handle_key(key) {
                CircIntent::Quit => Action::Quit,
                CircIntent::RefreshRooms => Action::CircRefresh,
                CircIntent::OpenRoom { room_id } => Action::CircOpen { room_id },
                CircIntent::LoadOlder { room_id, before } => {
                    Action::CircLoadOlder { room_id, before }
                }
                CircIntent::BackToRooms => Action::CircBackToRooms,
                CircIntent::Warn(msg) => Action::Warn(msg),
                CircIntent::StartCompose { room_id, draft } => {
                    Action::CircCompose { room_id, draft }
                }
                CircIntent::SendMessage { room_id, content } => {
                    Action::CircSend { room_id, content }
                }
                CircIntent::RetryFailed { room_id, contents } => {
                    Action::CircRetry { room_id, contents }
                }
                CircIntent::DeleteMessage {
                    room_id,
                    message_id,
                } => Action::CircDeleteMessage {
                    room_id,
                    message_id,
                },
                CircIntent::FlagMessage {
                    room_id,
                    message_id,
                    reason,
                } => Action::CircFlagMessage {
                    room_id,
                    message_id,
                    reason,
                },
                CircIntent::OpenProfile { username } => Action::ProfileOpenUser { username },
                CircIntent::OpenDm { username, user_id } => Action::OpenCmailWith {
                    username,
                    // The id saves a lookup when we have it; an empty one means
                    // the message never carried it, and the username is enough.
                    user_id: (!user_id.is_empty()).then_some(user_id),
                },
                CircIntent::MuteUser { room_id, username } => {
                    Action::CircMuteUser { room_id, username }
                }
                CircIntent::LoadRoomUsers { room_id } => Action::CircLoadRoomUsers { room_id },
                CircIntent::OpenUrl(url) => Action::OpenUrl { url },
                CircIntent::CopyText(text) => Action::CopyText { text },
                CircIntent::PlayJukebox(track) => Action::PlayPressed { track: Some(track) },
                CircIntent::None => Action::None,
            },
            Screen::Bookmarks(s) => match s.handle_key(key) {
                BookmarksIntent::Quit => Action::Quit,
                BookmarksIntent::Refresh => Action::BookmarksRefresh,
                BookmarksIntent::LoadMore => Action::BookmarksMore {
                    cursor: s.list.next_cursor.clone(),
                },
                BookmarksIntent::RemoveSelected { bookmark_id } => {
                    Action::BookmarkRemove { bookmark_id }
                }
                BookmarksIntent::OpenSelected {
                    post_id,
                    highlight_reply_id,
                } => Action::OpenPostDetailById {
                    post_id,
                    highlight_reply_id,
                },
                BookmarksIntent::PlayJukebox(track) => Action::PlayPressed { track },
                BookmarksIntent::OpenJukebox(url) => Action::OpenUrl { url },
                BookmarksIntent::None => Action::None,
            },
            Screen::Topics(s) => match s.handle_key(key) {
                TopicsIntent::Quit => Action::Quit,
                TopicsIntent::Refresh => Action::TopicsRefresh,
                TopicsIntent::OpenSelected { slug } => Action::TopicOpen { slug },
                TopicsIntent::ToggleFollow { slug } => Action::ToggleTopicFollow { slug },
                TopicsIntent::ToggleMute { slug } => Action::ToggleTopicMute { slug },
                TopicsIntent::None => Action::None,
            },
            Screen::TopicFeed(s) => match s.handle_key(key) {
                TopicFeedIntent::Quit => Action::Quit,
                TopicFeedIntent::Back => Action::PopScreen,
                TopicFeedIntent::Refresh => Action::TopicFeedRefresh {
                    slug: s.slug.clone(),
                },
                TopicFeedIntent::LoadMore => Action::TopicFeedMore {
                    slug: s.slug.clone(),
                    cursor: s.list.next_cursor.clone(),
                },
                TopicFeedIntent::OpenSelected { post_id } => Action::OpenPostDetailById {
                    post_id,
                    highlight_reply_id: None,
                },
                TopicFeedIntent::ToggleFollow { slug } => Action::ToggleTopicFollow { slug },
                TopicFeedIntent::ToggleMute { slug } => Action::ToggleTopicMute { slug },
                TopicFeedIntent::PlayJukebox(track) => Action::PlayPressed { track },
                TopicFeedIntent::OpenJukebox(url) => Action::OpenUrl { url },
                TopicFeedIntent::EditEntry {
                    post_id,
                    content,
                    title,
                    topics,
                    is_public,
                    is_nsfw,
                } => Action::EditEntry {
                    post_id,
                    content,
                    title,
                    topics,
                    is_public,
                    is_nsfw,
                },
                TopicFeedIntent::FlagEntry { post_id, reason } => {
                    Action::FlagEntry { post_id, reason }
                }
                TopicFeedIntent::None => Action::None,
            },
            Screen::PostDetail(s) => match s.handle_key(key) {
                PostDetailIntent::CopyText(text) => Action::CopyText { text },
                PostDetailIntent::Quit => Action::Quit,
                PostDetailIntent::Back => Action::PopScreen,
                PostDetailIntent::RefreshReplies => Action::PostDetailRefreshReplies {
                    post_id: s.entry.post_id.clone(),
                },
                PostDetailIntent::LoadMoreReplies => Action::PostDetailMoreReplies {
                    post_id: s.entry.post_id.clone(),
                    cursor: s.next_replies_cursor.clone(),
                },
                PostDetailIntent::Reply => Action::StartComposeReply {
                    post_id: s.entry.post_id.clone(),
                    parent_reply_id: None,
                    prefill: String::new(),
                },
                PostDetailIntent::QuoteReply => Action::StartComposeReply {
                    post_id: s.entry.post_id.clone(),
                    parent_reply_id: None,
                    prefill: format!(
                        "> @{}: {}\n\n",
                        s.entry.author_username,
                        first_line(&s.quote_text())
                    ),
                },
                PostDetailIntent::ContentWarningToggled => Action::PostDetailFetchImages,
                PostDetailIntent::Warn(msg) => Action::Warn(msg),
                PostDetailIntent::DeleteEntryConfirmed => Action::DeleteEntry {
                    post_id: s.entry.post_id.clone(),
                },
                PostDetailIntent::Bookmark => Action::BookmarkPost {
                    post_id: s.entry.post_id.clone(),
                },
                PostDetailIntent::BookmarkReply { reply_id } => Action::BookmarkReply { reply_id },
                PostDetailIntent::SetAttending { post_id, attend } => {
                    Action::SetAttending { post_id, attend }
                }
                PostDetailIntent::LoadAttendees { post_id, cursor } => {
                    Action::LoadAttendees { post_id, cursor }
                }
                PostDetailIntent::ToggleWatch => Action::SetThreadWatch {
                    post_id: s.entry.post_id.clone(),
                    // Unknown state defaults to "start watching".
                    watch: !s.watching.unwrap_or(false),
                },
                PostDetailIntent::OpenUrl(url) => Action::OpenUrl { url },
                PostDetailIntent::PlayJukebox(track) => Action::PlayPressed { track },
                PostDetailIntent::EditEntry {
                    post_id,
                    content,
                    title,
                    topics,
                    is_public,
                    is_nsfw,
                } => Action::EditEntry {
                    post_id,
                    content,
                    title,
                    topics,
                    is_public,
                    is_nsfw,
                },
                PostDetailIntent::EditReply { reply_id, content } => {
                    Action::EditReply { reply_id, content }
                }
                PostDetailIntent::FlagEntry { post_id, reason } => {
                    Action::FlagEntry { post_id, reason }
                }
                PostDetailIntent::FlagReply { reply_id, reason } => {
                    Action::FlagReply { reply_id, reason }
                }
                PostDetailIntent::None => Action::None,
            },
            Screen::Compose(s) => match s.handle_key(key) {
                ComposeIntent::Quit => Action::Quit,
                ComposeIntent::Submit => Action::ComposeSubmit,
                ComposeIntent::Edit => Action::ComposeReEdit,
                ComposeIntent::None => Action::None,
            },
            Screen::Editor(s) => match s.handle_key(key) {
                EditorIntent::Save => Action::EditorSave,
                EditorIntent::Cancel => Action::EditorCancel,
                EditorIntent::None => Action::None,
            },
            Screen::Settings(s) => match s.handle_key(key) {
                SettingsIntent::Quit => Action::Quit,
                SettingsIntent::Cancel => Action::PopScreen,
                SettingsIntent::Submit { update } => Action::SettingsSubmit { update },
                SettingsIntent::None => Action::None,
            },
            Screen::Journal(s) => match s.handle_key(key) {
                JournalIntent::Quit => Action::Quit,
                JournalIntent::LoadMore => Action::JournalMore {
                    cursor: s.next_cursor.clone(),
                },
                JournalIntent::Refresh => Action::JournalRefresh,
                JournalIntent::Compose => Action::StartComposeNote,
                JournalIntent::EditSelected {
                    note_id,
                    content,
                    topics,
                } => Action::StartEditNote {
                    note_id,
                    prefill: content,
                    topics,
                },
                JournalIntent::DeleteSelected { note_id } => Action::DeleteNote { note_id },
                JournalIntent::ShowRevisions { note_id } => {
                    Action::JournalShowRevisions { note_id }
                }
                JournalIntent::MoreRevisions { note_id, cursor } => {
                    Action::JournalMoreRevisions { note_id, cursor }
                }
                JournalIntent::HideRevisions => {
                    // The screen already toggled `mode` back to Current; no spawn needed.
                    Action::None
                }
                JournalIntent::None => Action::None,
            },
            Screen::Profile(s) => match s.handle_key(key) {
                ProfileIntent::Quit => Action::Quit,
                ProfileIntent::Back => Action::PopScreen,
                ProfileIntent::SelectTab(tab) => {
                    let username = s
                        .username
                        .clone()
                        .or_else(|| s.user.as_ref().map(|u| u.username.clone()))
                        .unwrap_or_default();
                    let user_id = s.user.as_ref().map(|u| u.id.clone());
                    Action::ProfileSelectTab {
                        tab,
                        username,
                        user_id,
                    }
                }
                ProfileIntent::LoadMoreCurrentTab => {
                    let username = s
                        .username
                        .clone()
                        .or_else(|| s.user.as_ref().map(|u| u.username.clone()))
                        .unwrap_or_default();
                    let user_id = s.user.as_ref().map(|u| u.id.clone());
                    let cursor = match s.tab {
                        ProfileTab::Info => None,
                        ProfileTab::Posts => s.posts.next_cursor.clone(),
                        ProfileTab::Replies => s.replies.next_cursor.clone(),
                        ProfileTab::Followers => s.followers.next_cursor.clone(),
                        ProfileTab::Following => s.following.next_cursor.clone(),
                        // § List a User's Guilds is not paginated: at most six
                        // rows and a cursor that is always null.
                        ProfileTab::Guilds => None,
                    };
                    Action::ProfileLoadMore {
                        tab: s.tab,
                        username,
                        user_id,
                        cursor,
                    }
                }
                ProfileIntent::RefreshCurrentTab => {
                    let username = s
                        .username
                        .clone()
                        .or_else(|| s.user.as_ref().map(|u| u.username.clone()))
                        .unwrap_or_default();
                    let user_id = s.user.as_ref().map(|u| u.id.clone());
                    Action::ProfileRefresh {
                        tab: s.tab,
                        username,
                        user_id,
                    }
                }
                ProfileIntent::ToggleFollow => {
                    if let Some(u) = &s.user {
                        Action::ProfileToggleFollow {
                            user_id: u.id.clone(),
                            follow_id: u.follow_id.clone(),
                        }
                    } else {
                        Action::None
                    }
                }
                ProfileIntent::MessageUser { username, user_id } => {
                    Action::OpenCmailWith { username, user_id }
                }
                ProfileIntent::EditOwnProfile => Action::OpenEditProfile,
                ProfileIntent::PinPost { post_id, pin } => Action::PinPost { post_id, pin },
                ProfileIntent::OpenPost { post_id } => Action::OpenPostDetailById {
                    post_id,
                    highlight_reply_id: None,
                },
                ProfileIntent::OpenReply { post_id, reply_id } => Action::OpenPostDetailById {
                    post_id,
                    highlight_reply_id: Some(reply_id),
                },
                ProfileIntent::OpenUser { username } => Action::ProfileOpenUser { username },
                // The Guilds tab opens the same detail screen the guilds index
                // does, which is where joining and the badge move live.
                ProfileIntent::OpenGuild { slug } => Action::GuildOpen { slug },
                ProfileIntent::PokeUser { username } => Action::PokeUser { username },
                ProfileIntent::EditEntry { post_id, content } => {
                    // The intent carries only the body; the rest of the
                    // editable field set (§ Edit Entry) comes off the row the
                    // Posts tab is already holding, so the edit form opens on
                    // the whole entry without a re-fetch.
                    let held = s.posts.items.iter().find(|e| e.post_id == post_id);
                    Action::EditEntry {
                        title: held.and_then(|e| e.title.clone()),
                        topics: held.map(|e| e.topics.clone()).unwrap_or_default(),
                        is_public: held.is_some_and(|e| e.is_public),
                        is_nsfw: held.is_some_and(|e| e.is_nsfw),
                        post_id,
                        content,
                    }
                }
                ProfileIntent::None => Action::None,
            },
            Screen::EditProfile(s) => match s.handle_key(key) {
                EditProfileIntent::Quit => Action::Quit,
                EditProfileIntent::Cancel => Action::PopScreen,
                EditProfileIntent::Submit { update } => Action::SubmitEditProfile { update },
                EditProfileIntent::None => Action::None,
            },
            Screen::Guilds(s) => match s.handle_key(key) {
                GuildsIntent::Quit => Action::Quit,
                GuildsIntent::Refresh => Action::GuildsRefresh,
                GuildsIntent::LoadMore => Action::GuildsMore {
                    cursor: s.list.next_cursor.clone(),
                },
                GuildsIntent::OpenSelected { slug } => Action::GuildOpen { slug },
                GuildsIntent::None => Action::None,
            },
            Screen::Guild(s) => match s.handle_key(key) {
                GuildIntent::Quit => Action::Quit,
                GuildIntent::Back => Action::PopScreen,
                GuildIntent::Refresh => Action::GuildRefresh {
                    slug: s.slug.clone(),
                    tab: s.tab,
                },
                GuildIntent::LoadMore => Action::GuildLoadMore {
                    slug: s.slug.clone(),
                    tab: s.tab,
                    cursor: match s.tab {
                        GuildTab::Threads => s.threads_cursor.clone(),
                        GuildTab::Members => s.members_cursor.clone(),
                    },
                },
                GuildIntent::SelectTab(tab) => Action::GuildSelectTab {
                    slug: s.slug.clone(),
                    tab,
                },
                GuildIntent::OpenThread { post_id } => Action::OpenPostDetailById {
                    post_id,
                    highlight_reply_id: None,
                },
                GuildIntent::Join => Action::GuildJoin {
                    slug: s.slug.clone(),
                },
                GuildIntent::Promote => Action::GuildPromote {
                    slug: s.slug.clone(),
                },
                GuildIntent::Leave => Action::GuildLeave {
                    slug: s.slug.clone(),
                },
                GuildIntent::Compose => Action::GuildComposeThread {
                    slug: s.slug.clone(),
                },
                GuildIntent::None => Action::None,
            },
            Screen::Search(s) => match s.handle_key(key) {
                SearchIntent::Quit => Action::Quit,
                SearchIntent::Back => Action::PopScreen,
                SearchIntent::Run { query } => Action::SearchRun { query },
                SearchIntent::OpenPost {
                    post_id,
                    highlight_reply_id,
                } => Action::OpenPostDetailById {
                    post_id,
                    highlight_reply_id,
                },
                SearchIntent::OpenUser { username } => Action::ProfileOpenUser { username },
                SearchIntent::None => Action::None,
            },
            Screen::Programs(s) => match s.handle_key(key) {
                ProgramsIntent::Quit => Action::Quit,
                ProgramsIntent::Warn(msg) => Action::Warn(msg),
                ProgramsIntent::Reload { query } => Action::ProgramsReload { query },
                ProgramsIntent::LoadMore { query, before } => {
                    Action::ProgramsMore { query, before }
                }
                ProgramsIntent::LoadSource {
                    program_id,
                    release,
                } => Action::ProgramSourceLoad {
                    program_id,
                    release,
                },
                ProgramsIntent::Publish {
                    name,
                    description,
                    runtime,
                    note,
                    source_path,
                } => Action::ProgramPublish {
                    name,
                    description,
                    runtime,
                    note,
                    source_path,
                },
                ProgramsIntent::Recall { program_id, purge } => {
                    Action::ProgramRecall { program_id, purge }
                }
                ProgramsIntent::SaveSource { path, bytes } => {
                    Action::ProgramSourceSave { path, bytes }
                }
                ProgramsIntent::None => Action::None,
            },
        }
    }

    /// Whether the menu, the help or a picture is open over the screen.
    fn is_overlaid(&self) -> bool {
        self.menu.is_some() || self.help.is_some() || self.image_modal.is_some()
    }

    /// Whether going to another section would drop a draft waiting under this
    /// screen (`Ctrl+F` from the editor, then an arrow). Says so, and the
    /// caller stays put.
    fn keeps_a_draft(&mut self) -> bool {
        let waiting = self.back_stack.iter().any(Screen::holds_draft);
        if waiting {
            self.toast = Some(Toast::warning(
                "you have a draft open underneath · esc goes back to it",
            ));
        }
        waiting
    }

    /// The keys that work on every screen. Answers whether this was one.
    fn handle_global_key(&mut self, key: event::KeyEvent) -> bool {
        // Esc closes the topics search box first, before its "back/menu" role.
        if key.code == KeyCode::Esc {
            if let Screen::Topics(s) = &mut self.screen {
                if s.clear_filter() {
                    return true;
                }
            }
            // An open flag-reason prompt owns Esc, so cancelling a report can't
            // also pop the screen out from under the reader.
            if let Screen::Feed(s) = &mut self.screen {
                if s.cancel_flag_prompt() {
                    return true;
                }
            }
            if let Screen::TopicFeed(s) = &mut self.screen {
                if s.cancel_flag_prompt() {
                    return true;
                }
            }
            if let Screen::PostDetail(s) = &mut self.screen {
                if s.cancel_flag_prompt() {
                    return true;
                }
            }
            if let Screen::Cmail(s) = &mut self.screen {
                if let Some(intent) = s.handle_escape() {
                    match intent {
                        CmailIntent::BackToConversations => {
                            self.leave_cmail_conversation();
                            self.spawn_cmail_conversations();
                        }
                        // Unfocusing the composer withdraws the flag now rather
                        // than leaving it to age out on the other screen.
                        CmailIntent::TypingIdle { conversation_id } => {
                            self.clear_cmail_typing_for(&conversation_id);
                        }
                        _ => {}
                    }
                    return true;
                }
            }
            // A sub-mode of Programs (source view, publish form, save prompt,
            // delete confirm) owns Esc: closing one must not also leave the
            // section, which is what the root-level "Esc opens the menu" below
            // would otherwise do.
            if let Screen::Programs(s) = &mut self.screen {
                if s.handle_escape() {
                    return true;
                }
            }
            if let Screen::Circ(s) = &mut self.screen {
                // Read the room before `handle_escape` unwinds it, so leaving
                // still knows which room's presence to withdraw.
                let open_room = s.open_room_id().map(str::to_string);
                if let Some(intent) = s.handle_escape() {
                    if matches!(intent, CircIntent::BackToRooms) {
                        self.leave_circ_presence(open_room);
                        // Leaving the room, not the tab, so its tasks stop and
                        // the parked slot is cleared: nothing is left to resume.
                        self.drop_parked_circ();
                        // Reached by a notification deep link rather than
                        // through the tab bar, so going "back" means the screen
                        // the reader actually came from, not the room list they
                        // never saw.
                        if let Some(origin) = self.circ_return_to.take() {
                            self.goto_root(origin);
                            return true;
                        }
                        self.spawn_circ_rooms();
                    }
                    return true;
                }
            }
        }

        // Esc is the reflexive "back": pop to the previous screen when there is
        // one; on a top-level section (nothing to pop) it opens the overlay menu.
        if key.code == KeyCode::Esc {
            if self.back_stack.is_empty() {
                let authenticated = !self.screen.is_login();
                self.menu = Some(MenuOverlay::build(
                    authenticated,
                    false,
                    self.theme_kind.name(),
                    self.update_available.as_ref().map(|r| r.version.as_str()),
                ));
            } else {
                self.pop_screen();
            }
            return true;
        }

        // Backspace mirrors Esc's "back" globally (so the help overlay can
        // advertise it honestly), but only where there's somewhere to return to.
        // It's also a text-delete key, so defer to the focused field on input
        // screens, and it has no menu role at the top level.
        if key.code == KeyCode::Backspace
            && !self.screen.accepts_text_input()
            && !self.back_stack.is_empty()
        {
            self.pop_screen();
            return true;
        }

        // `?` opens the help overlay, except where a screen captures text input.
        if key.code == KeyCode::Char('?') && !self.screen.accepts_text_input() {
            self.help = Some(HelpOverlay::new());
            return true;
        }

        // Ctrl+G asks for a fresh verification mail, but only once the server
        // has actually refused us for an unverified address (v0.8.4 § Access,
        // § Resend Verification Email). Armed that narrowly, it can't shadow a
        // screen binding for anyone whose account is fine.
        if self.email_unverified
            && key.code == KeyCode::Char('g')
            && key.modifiers.contains(KeyModifiers::CONTROL)
        {
            // 1/min, 5/hour (§ Resend Verification Email): a press the limiter
            // would hold must not send itself later, logged out or not.
            if !self.refuse_if_rate_limited(EndpointKey::AuthResendVerification, "resending") {
                self.spawn_resend_verification();
            }
            return true;
        }

        // Section nav: ←/→ cycle, on screens that don't capture text. The `1`-`0`
        // jump keys are gone — an eleventh section (Programs) left the digits a
        // key short, and a partial set would have been worse than none. Digits
        // now reach the screen underneath like any other character. Tab is
        // deliberately NOT a section key either: it switches sub-tabs within a
        // screen (profile tabs, guild tabs, settings fields).
        if !self.screen.accepts_text_input() {
            match key.code {
                KeyCode::Right | KeyCode::Left if self.keeps_a_draft() => return true,
                KeyCode::Right => {
                    let next = self.current_root.unwrap_or(RootKind::Feed).next();
                    self.goto_root(next);
                    return true;
                }
                KeyCode::Left => {
                    let prev = self.current_root.unwrap_or(RootKind::Feed).prev();
                    self.goto_root(prev);
                    return true;
                }
                _ => {}
            }
        }

        // Shuffle toggle (`S`): global on any non-text screen, and unlike the
        // other player keys it works while idle too — enabling shuffle with
        // nothing playing starts a random jukebox track. Crossterm reports an
        // uppercase letter with a SHIFT modifier (or none, terminal-dependent),
        // so accept both.
        if !self.screen.accepts_text_input()
            && key.code == KeyCode::Char('S')
            && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT)
        {
            self.toggle_shuffle();
            return true;
        }

        // Image toggle (`i`): global on any non-text screen. Flips inline image
        // rendering off/on and forces a full clear — both a personal preference
        // and the recovery key when a terminal mis-reports its graphics support
        // and an image post renders as a screenful of raw protocol bytes.
        if !self.screen.accepts_text_input() && key.code == KeyCode::Char('i') {
            self.toggle_images();
            return true;
        }

        // Search (Ctrl+F): global once signed in (a Ctrl combo never types), opens
        // the search overlay unless it's already the active screen.
        if key.code == KeyCode::Char('f')
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && !matches!(self.screen, Screen::Search(_) | Screen::Login(_))
        {
            self.push_screen(Screen::Search(SearchScreen::new()));
            return true;
        }

        // Jukebox player controls, active only while something is playing and no
        // field is capturing text. `p` is left to the browse screens that bind it
        // to play/switch a focused track; on every other screen it toggles pause.
        // Allow no modifiers (so `Ctrl+d` Settings-save etc. still pass through)
        // or a bare SHIFT — `<` / `>` arrive shifted, and shifted letters are
        // distinct `Char` values, so the existing lowercase arms can't collide.
        if self.now_playing.is_some()
            && !self.screen.accepts_text_input()
            && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT)
        {
            let on_browse_screen = matches!(
                self.screen,
                Screen::Feed(_)
                    | Screen::PostDetail(_)
                    | Screen::TopicFeed(_)
                    | Screen::Bookmarks(_)
            );
            match key.code {
                KeyCode::Char('s') => {
                    self.player_stop();
                    return true;
                }
                KeyCode::Char('[') => {
                    self.player_volume(-5);
                    return true;
                }
                KeyCode::Char(']') => {
                    self.player_volume(5);
                    return true;
                }
                // mpv's own playlist-navigation keys.
                KeyCode::Char('<') => {
                    self.player_prev();
                    return true;
                }
                KeyCode::Char('>') => {
                    self.player_next();
                    return true;
                }
                KeyCode::Char('p') if !on_browse_screen => {
                    self.player_toggle_pause();
                    return true;
                }
                _ => {}
            }
        }

        false
    }

    async fn handle_terminal_event(&mut self, ev: Event) {
        // Bracketed paste (enabled in main) arrives as one atomic event. The
        // editor inserts it verbatim; single-line fields take it with newlines
        // collapsed so a multi-line clipboard can't break out of the field or
        // trigger Enter/submit. Handled before the key conversion below since a
        // Paste carries no KeyEvent.
        if let Event::Paste(data) = ev {
            // Something is open over the screen: a paste must not go into a
            // field the reader cannot see.
            if self.is_overlaid() {
                return;
            }
            match &mut self.screen {
                Screen::Editor(s) => s.paste(&data),
                Screen::Login(s) => s.paste_into_focused(&data),
                Screen::Compose(s) => s.paste_into_focused(&data),
                Screen::EditProfile(s) => s.paste_into_focused(&data),
                Screen::Cmail(s) => {
                    s.paste_text(&data);
                    // A paste changes the draft without a keystroke reaching
                    // handle_key, so nothing else would mark the composer as
                    // active and the flag would never go up for someone who
                    // pastes a message and pauses before sending. The editor
                    // hand-back path does the same thing for the same reason.
                    let drafting = s.typing_conversation().map(str::to_string);
                    if let Some(conversation_id) = drafting {
                        self.note_cmail_typing(conversation_id);
                    }
                    return;
                }
                Screen::Circ(s) => s.paste_text(&data),
                Screen::Search(s) => s.paste_text(&data),
                Screen::Programs(s) => s.paste_text(&data),
                // No-ops unless a flag-reason prompt is open, so they are safe
                // to route unconditionally.
                Screen::Feed(s) => s.paste_text(&data),
                Screen::TopicFeed(s) => s.paste_text(&data),
                Screen::PostDetail(s) => s.paste_text(&data),
                Screen::Topics(s) if s.is_filtering() => {
                    s.paste_filter(&super::input::collapse_newlines(&data));
                }
                _ => {}
            }
            return;
        }
        let key = match ev {
            Event::Key(k) if k.kind == event::KeyEventKind::Press => k,
            // Mouse wheel → one selection step per notch. Button+scroll reporting
            // is enabled in main; motion tracking is not, so the mouse doesn't
            // flood events when moved.
            Event::Mouse(m) => match m.kind {
                event::MouseEventKind::ScrollDown if self.is_overlaid() => {
                    synthetic_key(KeyCode::Down)
                }
                event::MouseEventKind::ScrollUp if self.is_overlaid() => synthetic_key(KeyCode::Up),
                event::MouseEventKind::ScrollDown => {
                    // Symmetry with ScrollUp: `down` leaves select mode at the
                    // tail, and a wheel notch should not do that either.
                    if let Screen::Circ(s) = &mut self.screen {
                        if s.wheel_scroll(false) {
                            return;
                        }
                    }
                    // Same reasoning on post detail, where the arrows now move
                    // the reply selection: the wheel scrolls the thread, it
                    // never picks a reply out of it.
                    if let Screen::PostDetail(s) = &mut self.screen {
                        s.wheel_scroll(false);
                        return;
                    }
                    synthetic_key(KeyCode::Down)
                }
                event::MouseEventKind::ScrollUp => {
                    // A wheel notch is a *scroll* and must never change mode. In
                    // cIRC `up` now enters message-select, where letters are read
                    // as commands, so synthesising `Up` here would put a reader
                    // who was only scrolling into a mode where the next word they
                    // type runs `d`, `y`, `m` and `F` against their own messages.
                    // Scroll that pane directly instead of going through a key.
                    if let Screen::Circ(s) = &mut self.screen {
                        if s.wheel_scroll(true) {
                            return;
                        }
                    }
                    if let Screen::PostDetail(s) = &mut self.screen {
                        s.wheel_scroll(true);
                        return;
                    }
                    synthetic_key(KeyCode::Up)
                }
                _ => return,
            },
            _ => return,
        };

        // A modal picture swallows the next key, whatever it is.
        //
        // This must be the FIRST handler. It used to sit far below, after Esc,
        // after the arrow section navigation, after Ctrl+F and after the player
        // keys, so "any key closes" was simply false: Esc with a picture
        // open left the cIRC room, wiped the composer draft and the queued
        // failed sends, and left the picture painted over the room list. A
        // reader dismissing a photo means "close this", never "quit", "delete"
        // or "take me somewhere else".
        if self.image_modal.is_some() {
            self.image_modal = None;
            *self.image_modal_proto.borrow_mut() = None;
            // The picture was painted in pixels over the cells; ratatui only
            // repaints cells it believes changed, so the frame underneath has to
            // be redrawn from scratch.
            self.force_clear = true;
            return;
        }

        // The help overlay owns the keyboard while it is up: scroll keys move
        // its body, Ctrl+C still quits, anything else dismisses it.
        if let Some(help) = &mut self.help {
            match help.handle_key(key) {
                HelpIntent::None => {}
                HelpIntent::Close => self.help = None,
                HelpIntent::Quit => self.should_quit = true,
            }
            return;
        }

        // If the overlay menu is open, route the key there.
        if let Some(menu) = &mut self.menu {
            match menu.handle_key(key) {
                MenuIntent::None => {}
                MenuIntent::Cancel => self.menu = None,
                MenuIntent::Back => {
                    self.menu = None;
                    self.pop_screen();
                }
                MenuIntent::Logout => {
                    self.menu = None;
                    self.logout().await;
                }
                MenuIntent::CycleTheme => {
                    self.cycle_theme();
                    // Keep the menu open with a refreshed label so the user can
                    // cycle repeatedly and watch the palette change live.
                    if let Some(menu) = &mut self.menu {
                        menu.refresh_theme_label(self.theme_kind.name());
                    }
                }
                MenuIntent::OpenUpdate => {
                    self.menu = None;
                    // Opens the release page and stops there. cs-tui never
                    // downloads or installs anything: rewriting its own binary
                    // would be a trust problem and would fight whatever package
                    // manager put it there.
                    if let Some(url) = self.update_available.as_ref().map(|r| r.url.clone()) {
                        match super::open::open_url(&url) {
                            Ok(()) => {
                                self.toast = Some(Toast::confirmation("opening in browser…"));
                            }
                            Err(e) => {
                                tracing::debug!(error = %e, %url, "failed to open release page");
                                self.toast = Some(Toast::warning("couldn't open your browser"));
                            }
                        }
                    }
                }
                MenuIntent::Quit => self.should_quit = true,
            }
            return;
        }

        // A keystroke with a room open is what "the user is still here" means
        // (§ Announce Your Presence): stamp it so the next heartbeat carries an
        // honest `lastActivity`, and poke the heartbeat task so somebody coming
        // back from idle stops reading as idle straight away. Done before the
        // global interceptors, since a key they swallow is activity too.
        self.note_circ_activity();

        // Before the shortcuts below: a confirmation waiting on the screen owns
        // this key. Esc, `?` or an arrow used to leave it armed, and a `y` much
        // later went through with it.
        if !self.screen.awaits_confirmation() && self.handle_global_key(key) {
            return;
        }

        // Phase 1: derive an Action with a mutable borrow on the active screen.
        let action = Self::route_key(&mut self.screen, key);

        // Phase 2: apply the action with full mutable access to self.
        match action {
            Action::None => {}
            Action::Quit => self.should_quit = true,
            Action::LoginSubmit { email, password } => self.spawn_login(email, password),
            Action::FeedRefresh => self.spawn_feed_initial(),
            Action::FeedMore { cursor } => self.spawn_feed_more(cursor),
            Action::NotificationsRefresh => {
                let (filter, types) = self.notification_query();
                self.spawn_notifications_initial(filter, types);
            }
            Action::NotificationsMore { cursor } => {
                let (filter, types) = self.notification_query();
                self.spawn_notifications_more(filter, types, cursor);
            }
            Action::NotificationsMarkOne { notification_id } => {
                if self.block_write_if_offline() {
                    return;
                }
                if let Screen::Notifications(s) = &mut self.screen {
                    s.mark_local(&notification_id);
                }
                // Only an exact figure moves. A capped one (`exact: false`) is a
                // lower bound, and v0.9.0 shows "99+" only while it sits at 100:
                // knocking it to 99 would claim 99 unread over an inbox that may
                // hold hundreds. The resync after the mark brings the real figure.
                if self.unread_count.exact {
                    self.unread_count.count = self.unread_count.count.saturating_sub(1);
                }
                self.spawn_mark_notification_read(notification_id);
            }
            Action::NotificationsMarkAll => {
                if self.block_write_if_offline() {
                    return;
                }
                if let Screen::Notifications(s) = &mut self.screen {
                    s.mark_all_local();
                }
                // Reset the whole figure, not just the number: leaving a stale
                // `exact: false` beside a zeroed count would paint "99+" over an
                // inbox the user has just cleared. The delayed resync then
                // reports whatever the 5,000-per-call ceiling left behind
                // (§ Mark All as Read).
                self.unread_count = UnreadCount::default();
                self.spawn_mark_all_notifications_read();
            }
            Action::CmailRefresh => self.spawn_cmail_conversations(),
            Action::OpenCmailWith { username, user_id } => {
                self.open_cmail_with(username, user_id);
            }
            Action::CmailOpen { conversation_id } => {
                // Switching threads withdraws the flag from the one being left.
                self.leave_cmail_conversation();
                if let Screen::Cmail(s) = &mut self.screen {
                    s.open_conversation(&conversation_id);
                }
                self.spawn_cmail_messages(conversation_id.clone(), None);
                self.spawn_cmail_stream(conversation_id);
            }
            Action::CmailLoadOlder {
                conversation_id,
                before,
            } => self.spawn_cmail_messages(conversation_id, before),
            Action::CmailStart { username } => {
                if self.block_write_if_offline()
                    || self.refuse_if_rate_limited(EndpointKey::CmailStart, "messaging")
                {
                    return;
                }
                self.spawn_cmail_start(username);
            }
            Action::CmailCompose {
                conversation_id,
                draft,
            } => {
                // The editor swallows every keystroke, so the screen can no
                // longer report typing; take the flag down and let the return
                // trip raise it again.
                self.clear_cmail_typing_for(&conversation_id);
                let screen =
                    EditorScreen::new(EditorPurpose::CmailMessage { conversation_id }, &draft);
                self.push_screen(Screen::Editor(screen));
            }
            Action::CmailSend {
                conversation_id,
                content,
            } => {
                if self.block_write_if_offline() {
                    self.refuse_cmail_sends(&conversation_id, std::iter::once(content));
                    return;
                }
                // Sending clears the flag server-side (§ Typing Indicator), so
                // only our own heartbeat needs stopping, not a `DELETE`.
                self.typing.take_published();
                self.spawn_cmail_send(conversation_id, content);
            }
            Action::CmailRetry {
                conversation_id,
                contents,
            } => {
                if self.block_write_if_offline() {
                    self.refuse_cmail_sends(&conversation_id, contents);
                    return;
                }
                for content in contents {
                    self.spawn_cmail_send(conversation_id.clone(), content);
                }
            }
            Action::CmailBackToConversations => {
                self.leave_cmail_conversation();
                if let Screen::Cmail(s) = &mut self.screen {
                    s.mode = super::cmail::CmailMode::Conversations;
                }
                self.spawn_cmail_conversations();
            }
            Action::CmailTypingActive { conversation_id } => {
                self.note_cmail_typing(conversation_id);
            }
            Action::CmailTypingIdle { conversation_id } => {
                self.clear_cmail_typing_for(&conversation_id);
            }
            Action::Warn(msg) => self.toast = Some(Toast::warning(msg)),
            Action::CircDeepLink { room_slug } => self.circ_deep_link(room_slug),
            Action::CircRefresh => {
                let open_room = self.live_circ_room.take();
                self.leave_circ_presence(open_room);
                self.circ_unread = 0;
                self.spawn_circ_rooms();
            }
            Action::CircOpen { room_id } => self.enter_circ_room(room_id),
            Action::CircLoadOlder { room_id, before } => {
                self.spawn_circ_messages(room_id, before);
            }
            Action::CircCompose { room_id, draft } => {
                let screen = EditorScreen::new(EditorPurpose::CircMessage { room_id }, &draft);
                self.push_screen(Screen::Editor(screen));
            }
            Action::CircSend { room_id, content } => {
                if self.block_write_if_offline() {
                    self.refuse_circ_sends(&room_id, std::iter::once(content));
                    return;
                }
                self.spawn_circ_send(room_id, content);
            }
            Action::CircRetry { room_id, contents } => {
                if self.block_write_if_offline() {
                    self.refuse_circ_sends(&room_id, contents);
                    return;
                }
                for content in contents {
                    self.spawn_circ_send(room_id.clone(), content);
                }
            }
            Action::CircBackToRooms => {
                // Leaving the room itself, not the tab: this is the polite
                // leave the spec asks for, and the point where the room really
                // does stop being ours.
                let open_room = self.live_circ_room.take();
                self.leave_circ_presence(open_room);
                self.circ_unread = 0;
                if let Screen::Circ(s) = &mut self.screen {
                    s.mode = super::circ::CircMode::Rooms;
                }
                self.spawn_circ_rooms();
            }
            Action::CircLoadRoomUsers { room_id } => self.spawn_circ_room_users(room_id),
            Action::CircDeleteMessage {
                room_id,
                message_id,
            } => {
                if self.block_write_if_offline()
                    || self.refuse_if_rate_limited(EndpointKey::CircDeleteMessage, "deleting")
                {
                    return;
                }
                self.spawn_circ_delete_message(room_id, message_id);
            }
            Action::CmailDeleteMessage {
                conversation_id,
                message_id,
            } => {
                if self.block_write_if_offline()
                    || self.refuse_if_rate_limited(EndpointKey::CmailDeleteMessage, "deleting")
                {
                    return;
                }
                self.spawn_cmail_delete_message(conversation_id, message_id);
            }
            Action::CircFlagMessage {
                room_id,
                message_id,
                reason,
            } => {
                if self.block_write_if_offline() {
                    return;
                }
                if self.refuse_if_rate_limited(EndpointKey::Flag, "reporting") {
                    return;
                }
                self.spawn_circ_flag_message(room_id, message_id, reason);
            }
            Action::CircMuteUser { room_id, username } => {
                // Muting is a slash command, so it draws on the send budget.
                if self.block_write_if_offline()
                    || self.refuse_if_rate_limited(EndpointKey::CircSend, "muting")
                {
                    return;
                }
                self.spawn_circ_mute_user(room_id, username);
            }
            Action::SearchRun { query } => {
                // § Search: 30/min, 60/hour, 200/day, on a quota the whole
                // site shares. A search the limiter would hold for an hour must
                // not run itself an hour later.
                if self.refuse_if_rate_limited(EndpointKey::Search, "searching") {
                    self.handle_bg_event(BgEvent::SearchResults(Err("rate limited".to_string())));
                    return;
                }
                self.spawn_search(query);
            }
            Action::ProgramsReload { query } => self.spawn_programs(*query, None),
            Action::ProgramsMore { query, before } => {
                self.spawn_programs(*query, Some(before));
            }
            Action::ProgramSourceLoad {
                program_id,
                release,
            } => self.spawn_program_source(program_id, release),
            Action::ProgramPublish {
                name,
                description,
                runtime,
                note,
                source_path,
            } => {
                if self.block_write_if_offline() {
                    if let Screen::Programs(s) = &mut self.screen {
                        s.apply_published(Err("you're offline".into()));
                    }
                    return;
                }
                if self.refuse_if_rate_limited(EndpointKey::ProgramsPublish, "publishing") {
                    if let Screen::Programs(s) = &mut self.screen {
                        s.apply_published(Err("rate limited".into()));
                    }
                    return;
                }
                self.spawn_program_publish(name, description, runtime, note, source_path);
            }
            Action::ProgramRecall { program_id, purge } => {
                if self.block_write_if_offline() {
                    // The confirm set the list loading before the intent left
                    // the screen. Nothing is going to answer, and a stuck
                    // `loading` also suppresses every later load-more error
                    // (`list::load_more_error` returns None while it is set).
                    if let Screen::Programs(s) = &mut self.screen {
                        s.list.loading = false;
                    }
                    return;
                }
                self.spawn_program_recall(program_id, purge);
            }
            Action::ProgramSourceSave { path, bytes } => {
                self.spawn_program_source_save(path, bytes);
            }
            Action::BookmarksRefresh => self.spawn_bookmarks_initial(),
            Action::BookmarksMore { cursor } => self.spawn_bookmarks_more(cursor),
            Action::BookmarkRemove { bookmark_id } => {
                if self.block_write_if_offline()
                    || self.refuse_if_rate_limited(EndpointKey::BookmarksDelete, "removing")
                {
                    return;
                }
                if let Screen::Bookmarks(s) = &mut self.screen {
                    s.remove_local(&bookmark_id);
                }
                self.spawn_delete_bookmark(bookmark_id);
            }
            Action::TopicsRefresh => {
                // Invalidate the running warm-up, clear the cache, and re-warm.
                self.topics_epoch.fetch_add(1, Ordering::SeqCst);
                self.topics_cache.clear();
                self.topics_complete = false;
                if let Screen::Topics(s) = &mut self.screen {
                    s.set_topics(Vec::new(), false);
                }
                self.spawn_topics_prefetch();
                // Refresh the follow/mute prefs too.
                self.topic_prefs_loaded = true;
                self.spawn_topic_prefs_load();
            }
            Action::TopicOpen { slug } => {
                let mut new = TopicFeedScreen::new(slug.clone());
                new.set_topic_state(
                    self.topic_follows.contains(&slug),
                    self.topic_mutes.contains(&slug),
                );
                self.push_screen(Screen::TopicFeed(new));
                self.spawn_topic_feed_initial(&slug);
                // Opening a topic directly (e.g. from search) may precede ever
                // visiting the topics list, so make sure prefs get loaded.
                self.load_topic_prefs();
            }
            Action::ToggleTopicFollow { slug } => {
                if self.block_write_if_offline()
                    || !self.topic_prefs_ready()
                    || self.refuse_if_rate_limited(EndpointKey::SettingsUpdate, "following")
                {
                    return;
                }
                // Optimistic toggle; the marker flipping is the feedback. A failed
                // PATCH resyncs from the server (see TopicPrefsSaved).
                if self.topic_follows.contains(&slug) {
                    self.topic_follows.retain(|s| *s != slug);
                } else {
                    self.topic_follows.push(slug);
                }
                self.topic_prefs_unsaved.0 = true;
                self.topic_prefs_toggled();
            }
            Action::ToggleTopicMute { slug } => {
                if self.block_write_if_offline()
                    || !self.topic_prefs_ready()
                    || self.refuse_if_rate_limited(EndpointKey::SettingsUpdate, "muting")
                {
                    return;
                }
                if self.topic_mutes.contains(&slug) {
                    self.topic_mutes.retain(|s| *s != slug);
                } else {
                    self.topic_mutes.push(slug);
                }
                self.topic_prefs_unsaved.1 = true;
                self.topic_prefs_toggled();
            }
            Action::TopicFeedRefresh { slug } => self.spawn_topic_feed_initial(&slug),
            Action::TopicFeedMore { slug, cursor } => self.spawn_topic_feed_more(&slug, cursor),
            Action::PostDetailFetchImages => self.ensure_detail_images_fetched(),
            Action::PostDetailRefreshReplies { post_id } => {
                self.spawn_detail_replies_initial(&post_id);
                // `r` refreshes the whole thread, the event's head count too.
                if matches!(&self.screen, Screen::PostDetail(s) if s.entry.post_id == post_id && s.entry.event.is_some())
                {
                    self.spawn_attendance(&post_id);
                }
            }
            Action::PostDetailMoreReplies { post_id, cursor } => {
                self.spawn_detail_replies_more(&post_id, cursor);
            }
            Action::OpenPostDetailById {
                post_id,
                highlight_reply_id,
            } => {
                // Fast path: reuse the entry already in the current feed — but
                // skip a tombstoned one (a refresh may have marked it deleted),
                // so we fall through and fetch fresh rather than open a stale shell.
                if let Screen::Feed(s) = &self.screen {
                    if let Some(entry) = s
                        .list
                        .items
                        .iter()
                        .find(|e| e.post_id == post_id && !e.deleted)
                        .cloned()
                    {
                        self.enter_post_detail(entry, highlight_reply_id);
                        return;
                    }
                }
                if let Screen::TopicFeed(s) = &self.screen {
                    if let Some(entry) = s
                        .list
                        .items
                        .iter()
                        .find(|e| e.post_id == post_id && !e.deleted)
                        .cloned()
                    {
                        self.enter_post_detail(entry, highlight_reply_id);
                        return;
                    }
                }
                // Slow path: fetch entry first.
                self.spawn_open_post_detail_by_id(post_id, highlight_reply_id);
            }
            Action::OpenPostDetailBySlug { username, slug } => {
                self.spawn_open_post_detail_by_slug(username, slug);
            }
            Action::PopScreen => self.pop_screen(),
            Action::ProfileSelectTab {
                tab,
                username,
                user_id,
            } => {
                // Followers and Following are keyed by user id, and § List
                // Followers defaults a missing one to *your own*. So on someone
                // else's profile they wait for the profile to load, whose
                // arrival fetches the tab that is open (see `ProfileUser`),
                // rather than showing your lists under their name.
                let target = self.current_profile_target();
                if tab_waits_for_user_id(tab, user_id.as_deref(), &target) {
                    return;
                }
                self.spawn_profile_tab_fetch(tab, username, user_id, None, target);
            }
            Action::ProfileLoadMore {
                tab,
                username,
                user_id,
                cursor,
            } => {
                let target = self.current_profile_target();
                self.spawn_profile_tab_fetch(tab, username, user_id, cursor, target);
            }
            Action::ProfileRefresh {
                tab,
                username,
                user_id,
            } => {
                if let Screen::Profile(s) = &mut self.screen {
                    match tab {
                        ProfileTab::Info => s.loading_user = true,
                        ProfileTab::Posts => {
                            s.posts.loading = true;
                            s.posts.items.clear();
                            s.posts.next_cursor = None;
                        }
                        ProfileTab::Replies => {
                            s.replies.loading = true;
                            s.replies.items.clear();
                            s.replies.next_cursor = None;
                        }
                        ProfileTab::Followers => {
                            s.followers.loading = true;
                            s.followers.items.clear();
                            s.followers.next_cursor = None;
                        }
                        ProfileTab::Following => {
                            s.following.loading = true;
                            s.following.items.clear();
                            s.following.next_cursor = None;
                        }
                        ProfileTab::Guilds => {
                            // No cursor to clear: § List a User's Guilds is not
                            // paginated, so the tab never holds one.
                            s.guilds.loading = true;
                            s.guilds.items.clear();
                        }
                    }
                }
                let target = self.current_profile_target();
                // Same rule as `ProfileSelectTab`: § List Followers reads a
                // missing `userId` as your own, so someone else's lists wait
                // for their profile. Refreshing there re-reads the profile
                // instead, whose arrival fetches the open tab (see
                // `ProfileUser`); before, `r` on a profile that had failed to
                // load put your own followers under their name.
                if tab_waits_for_user_id(tab, user_id.as_deref(), &target) {
                    if let Screen::Profile(s) = &mut self.screen {
                        s.loading_user = true;
                    }
                    self.spawn_profile_user(username);
                    return;
                }
                self.spawn_profile_tab_fetch(tab, username, user_id, None, target);
            }
            Action::ProfileToggleFollow { user_id, follow_id } => {
                let key = if follow_id.is_some() {
                    EndpointKey::FollowsDelete
                } else {
                    EndpointKey::FollowsCreate
                };
                if self.block_write_if_offline() || self.refuse_if_rate_limited(key, "following") {
                    return;
                }
                if let Screen::Profile(s) = &mut self.screen {
                    s.follow_action_pending = true;
                }
                self.spawn_toggle_follow(user_id, follow_id);
            }
            Action::ProfileOpenUser { username } => {
                let mut screen = ProfileScreen::new_for(username.clone());
                screen.is_self = false;
                screen.is_root = false;
                // A profile reached by name can be your own (your row in
                // someone's followers list, your own search hit), and following,
                // messaging or poking yourself all fail server-side. Hand over
                // the viewer id so the screen can tell once the profile loads.
                screen.viewer_user_id = self.viewer_user_id.clone();
                self.push_screen(Screen::Profile(screen));
                self.spawn_profile_user(username);
            }
            Action::OpenEditProfile => {
                if self.reopen_unsent(|s| matches!(s, Screen::EditProfile(_))) {
                    return;
                }
                if let Screen::Profile(s) = &self.screen {
                    if let Some(u) = &s.user {
                        let screen = EditProfileScreen::from_user(u);
                        self.push_screen(Screen::EditProfile(screen));
                    }
                }
            }
            Action::SubmitEditProfile { update } => {
                if self.refuse_if_rate_limited(EndpointKey::UsersUpdateMe, "saving") {
                    self.screen.finish_form(Err("rate limited".to_string()));
                    return;
                }
                let form = self.screen.form().map(|(id, _)| id);
                self.spawn_update_own_profile(*update, form);
            }
            Action::PinPost { post_id, pin } => {
                if self.block_write_if_offline()
                    || self.refuse_if_rate_limited(EndpointKey::UsersUpdateMe, "pinning")
                {
                    return;
                }
                // Optimistic: flip the marker now (the ★/📌 is the feedback). A
                // failed PATCH resyncs via the ProfileUpdated error path.
                if let Screen::Profile(p) = &mut self.screen {
                    if let Some(u) = &mut p.user {
                        u.pinned_post_id = pin.then(|| post_id.clone());
                    }
                }
                let update = ProfileUpdate {
                    pinned_post_id: if pin {
                        cs_api::Patch::Set(post_id)
                    } else {
                        cs_api::Patch::Clear
                    },
                    ..Default::default()
                };
                self.spawn_update_own_profile(update, None);
            }
            Action::StartComposeEntry => {
                self.start_compose(ComposeKind::NewEntry, String::new())
                    .await;
            }
            Action::CopyText { text } => self.copy_text(&text),
            Action::OpenUrl { url } => {
                // A picture we can already draw opens here rather than in a
                // browser: the reader asked to see it, and we are a client that
                // can show it. Anything else, and any terminal without
                // graphics, still goes to the browser.
                if let Some(bytes) = self.held_image_bytes(&url) {
                    self.image_modal = Some((url, bytes));
                    *self.image_modal_proto.borrow_mut() = None;
                    return;
                }
                // Hands the link to the desktop browser. No network of ours, so
                // it's fine offline; just report success/failure via a toast.
                match super::open::open_url(&url) {
                    Ok(()) => self.toast = Some(Toast::confirmation("opening in browser…")),
                    Err(e) => {
                        tracing::debug!(error = %e, %url, "failed to open url");
                        self.toast = Some(Toast::warning("couldn't open your browser"));
                    }
                }
            }
            Action::PlayPressed { track } => self.play_pressed(track),
            Action::BookmarkPost { post_id } => {
                if self.block_write_if_offline()
                    || self.refuse_if_rate_limited(EndpointKey::BookmarksCreate, "bookmarking")
                {
                    return;
                }
                self.spawn_bookmark_post(post_id);
            }
            Action::BookmarkReply { reply_id } => {
                if self.block_write_if_offline()
                    || self.refuse_if_rate_limited(EndpointKey::BookmarksCreate, "bookmarking")
                {
                    return;
                }
                self.spawn_bookmark_reply(reply_id);
            }
            Action::SetAttending { post_id, attend } => {
                if self.block_write_if_offline()
                    || self.refuse_if_rate_limited(EndpointKey::EventsAttend, "attending")
                {
                    // The screen armed its in-flight guard when it asked.
                    if let Screen::PostDetail(s) = &mut self.screen {
                        s.attend_pending = false;
                    }
                    return;
                }
                self.spawn_set_attending(post_id, attend);
            }
            Action::LoadAttendees { post_id, cursor } => {
                self.spawn_attendees(post_id, cursor);
            }
            Action::SetThreadWatch { post_id, watch } => {
                let key = if watch {
                    EndpointKey::WatchCreate
                } else {
                    EndpointKey::WatchDelete
                };
                if self.block_write_if_offline() || self.refuse_if_rate_limited(key, "watching") {
                    return;
                }
                // Optimistically reflect the new state; the toggle result
                // reconciles (or rolls back) once it lands.
                if let Screen::PostDetail(s) = &mut self.screen {
                    if s.entry.post_id == post_id {
                        s.set_watching(watch);
                    }
                }
                self.spawn_set_thread_watch(post_id, watch);
            }
            Action::StartComposeReply {
                post_id,
                parent_reply_id,
                prefill,
            } => {
                self.start_compose(
                    ComposeKind::Reply {
                        post_id,
                        parent_reply_id,
                    },
                    prefill,
                )
                .await;
            }
            Action::EditEntry {
                post_id,
                content,
                title,
                topics,
                is_public,
                is_nsfw,
            } => {
                if self.block_write_if_offline() {
                    return;
                }
                let mut entry = self.held_entry(&post_id).unwrap_or_default();
                entry.post_id = post_id;
                entry.content = content;
                entry.title = title;
                entry.topics = topics;
                entry.is_public = is_public;
                entry.is_nsfw = is_nsfw;
                self.start_entry_edit(&entry).await;
            }
            Action::EditReply { reply_id, content } => {
                if self.block_write_if_offline() {
                    return;
                }
                let mut reply = self.held_reply(&reply_id).unwrap_or_default();
                reply.reply_id = reply_id;
                reply.content = content;
                self.start_reply_edit(&reply).await;
            }
            Action::FlagEntry { post_id, reason } => {
                if self.block_write_if_offline()
                    || self.refuse_if_rate_limited(EndpointKey::Flag, "reporting")
                {
                    return;
                }
                self.spawn_flag_entry(post_id, reason);
            }
            Action::FlagReply { reply_id, reason } => {
                if self.block_write_if_offline()
                    || self.refuse_if_rate_limited(EndpointKey::Flag, "reporting")
                {
                    return;
                }
                self.spawn_flag_reply(reply_id, reason);
            }
            Action::PokeUser { username } => self.poke_user(username),
            Action::ComposeSubmit => {
                if !self.refuse_throttled_compose() {
                    self.spawn_compose_submit();
                }
            }
            Action::ComposeReEdit => self.re_edit_compose().await,
            Action::EditorSave => self.editor_save(),
            Action::EditorCancel => self.pop_screen(),
            Action::DeleteEntry { post_id } => {
                self.spawn_delete_entry(post_id);
            }
            Action::StartComposeNote => {
                self.start_compose(ComposeKind::NewNote, String::new())
                    .await;
            }
            Action::StartEditNote {
                note_id,
                prefill,
                topics,
            } => {
                self.start_compose_note_edit(note_id, prefill, topics).await;
            }
            Action::JournalRefresh => {
                if let Screen::Journal(s) = &mut self.screen {
                    s.notes.clear();
                    s.next_cursor = None;
                    s.selected = 0;
                    s.loading = true;
                    s.error = None;
                }
                self.spawn_notes_initial();
            }
            Action::JournalMore { cursor } => self.spawn_notes_more(cursor),
            Action::JournalShowRevisions { note_id } => {
                if let Screen::Journal(s) = &mut self.screen {
                    s.loading_revisions = true;
                }
                self.spawn_note_revisions(note_id, None);
            }
            Action::JournalMoreRevisions { note_id, cursor } => {
                self.spawn_note_revisions(note_id, Some(cursor));
            }
            Action::DeleteNote { note_id } => {
                // Before the optimistic removal, like every other write.
                if self.block_write_if_offline() {
                    return;
                }
                if let Screen::Journal(s) = &mut self.screen {
                    s.remove_local(&note_id);
                }
                self.spawn_delete_note(note_id);
            }
            Action::SettingsSubmit { update } => {
                if self.refuse_if_rate_limited(EndpointKey::SettingsUpdate, "saving") {
                    self.handle_bg_event(BgEvent::SettingsSaved(Err("rate limited".to_string())));
                    return;
                }
                self.spawn_settings_save(*update);
            }
            Action::GuildsRefresh => self.spawn_guilds_initial(),
            Action::GuildsMore { cursor } => self.spawn_guilds_more(cursor),
            Action::GuildOpen { slug } => {
                let mut screen = GuildScreen::new(slug.clone());
                // Hand over the cached membership picture straight away, so the
                // first `J` or `P` prompt already names the badge guild instead
                // of falling back to the generic wording.
                if let Some(own) = &self.own_guilds {
                    screen.apply_own_guilds(Ok(own.clone()));
                }
                self.push_screen(Screen::Guild(screen));
                self.spawn_guild_open(slug);
                // Always re-read, not just when the cache is empty. It is only
                // ever refreshed by THIS client's own join/leave/promote, so a
                // membership changed on the website (or in another session)
                // leaves it wrong for the life of the process, and `arm_join`
                // refuses a legal join on the strength of it. The cached copy
                // above still fills the screen immediately; this corrects it.
                self.spawn_own_guilds();
            }
            Action::GuildRefresh { slug, tab } => {
                // Re-read the guild itself, not just the open tab. Join, promote
                // and leave all write a GUESS at the role and the headcounts
                // locally, and those helpers say a refresh replaces the guess
                // with the server's numbers. Refreshing only the tab left the
                // guess in place for the life of the screen, which in the worst
                // case leaves the role unknown so the badge key reads as dead.
                self.spawn_guild_info(&slug);
                self.spawn_guild_tab_initial(&slug, tab);
            }
            Action::GuildSelectTab { slug, tab } => self.spawn_guild_tab_initial(&slug, tab),
            Action::GuildLoadMore { slug, tab, cursor } => {
                self.spawn_guild_tab_more(&slug, tab, cursor)
            }
            Action::GuildJoin { slug } => {
                if self.refuse_if_rate_limited(EndpointKey::GuildsJoin, "joining") {
                    let result = Err("rate limited".to_string());
                    self.handle_bg_event(BgEvent::GuildJoined { slug, result });
                    return;
                }
                self.spawn_guild_join(slug);
            }
            Action::GuildPromote { slug } => {
                if self.refuse_if_rate_limited(EndpointKey::GuildsPromote, "switching") {
                    let result = Err("rate limited".to_string());
                    self.handle_bg_event(BgEvent::GuildPromoted { slug, result });
                    return;
                }
                self.spawn_guild_promote(slug);
            }
            Action::GuildLeave { slug } => {
                if self.refuse_if_rate_limited(EndpointKey::GuildsLeave, "leaving") {
                    let result = Err("rate limited".to_string());
                    self.handle_bg_event(BgEvent::GuildLeft { slug, result });
                    return;
                }
                self.spawn_guild_leave(slug);
            }
            Action::GuildComposeThread { slug } => {
                self.start_compose(ComposeKind::GuildThread { guild_slug: slug }, String::new())
                    .await;
            }
        }
    }

    fn handle_bg_event(&mut self, ev: BgEvent) {
        match ev {
            BgEvent::ApiSignal(signal) => self.handle_api_signal(signal),
            BgEvent::LoginResult(Ok(email)) => {
                let tokens = block_on(self.client.tokens());
                let session = Session {
                    tokens,
                    email: email.clone(),
                };
                if let Err(e) = session.save() {
                    tracing::warn!(error = %e, "session save failed");
                }
                // Rate limits are per account: another account's spent
                // budgets must not hold this one back. The same account keeps
                // them, since the server is still counting its requests.
                if !self.last_email.trim().eq_ignore_ascii_case(email.trim()) {
                    self.client.reset_rate_limits();
                }
                self.last_email = email;
                self.offline = false;
                self.enter_feed_initial();
            }
            BgEvent::LoginResult(Err(msg)) => {
                if let Screen::Login(s) = &mut self.screen {
                    s.finish_submit(Err(msg));
                }
            }
            BgEvent::FeedInitial(result) => {
                // Every entry page the user browses feeds the shuffle pool's
                // candidate list (here and in the other entry-carrying arms) —
                // free material for shuffle mode, at zero extra API cost.
                if let Ok((entries, _)) = &result {
                    self.shuffle_pool.harvest(entries);
                }
                if let Some(s) = held!(self, Feed) {
                    s.apply_initial(result);
                }
                // New entries may carry pictures we have not asked for yet.
                self.ensure_feed_images_fetched();
            }
            BgEvent::FeedMore { after, result } => {
                if let Ok((entries, _)) = &result {
                    self.shuffle_pool.harvest(entries);
                }
                if let Some(s) = held!(self, Feed, s if s.list.next_cursor == after) {
                    s.apply_more(result);
                }
                // New entries may carry pictures we have not asked for yet.
                self.ensure_feed_images_fetched();
            }
            BgEvent::FeedHead(entries) => {
                self.shuffle_pool.harvest(&entries);
                // Apply only if the feed is still on screen (the user may have
                // navigated away between the poll and now).
                let mut reload_head = false;
                if let Screen::Feed(s) = &mut self.screen {
                    match s.apply_new_head(entries) {
                        HeadUpdate::Prepended(n) => {
                            self.toast = Some(Toast::confirmation(format!("↑ {n} new")));
                        }
                        HeadUpdate::Gap => {
                            // More than a page of new posts arrived, so a clean
                            // prepend would leave a hole in the timeline. If the
                            // user is parked at the very top, reload from scratch
                            // so the newest posts surface without a manual `r`;
                            // if they're scrolled down reading, keep their place
                            // and just hint that a refresh is available.
                            if s.is_at_top() {
                                reload_head = true;
                            } else {
                                self.toast = Some(Toast::confirmation("new posts · r to refresh"));
                            }
                        }
                        HeadUpdate::None => {}
                    }
                }
                if reload_head {
                    self.spawn_feed_initial();
                    self.toast = Some(Toast::confirmation("↑ new posts"));
                }
                // New entries may carry pictures we have not asked for yet.
                self.ensure_feed_images_fetched();
            }
            BgEvent::UpdateAvailable { release, announce } => {
                if announce {
                    self.toast = Some(Toast::info(format!(
                        "cs-tui {} is available (esc menu for the link)",
                        release.version
                    )));
                }
                self.update_available = Some(release);
            }
            BgEvent::NotificationsInitial(epoch, result) => {
                if epoch != self.notifications_epoch.load(Ordering::SeqCst) {
                    return;
                }
                let mut next = None;
                if let Some(s) = held!(self, Notifications) {
                    next = s.apply_initial(result);
                }
                self.chase_notifications_page(next);
            }
            BgEvent::NotificationsMore(epoch, result) => {
                // A page from a superseded query would append rows the current
                // filter excludes and overwrite the live cursor with the old
                // query's, sending every later page down the wrong query.
                if epoch != self.notifications_epoch.load(Ordering::SeqCst) {
                    return;
                }
                let mut next = None;
                if let Some(s) = held!(self, Notifications) {
                    next = s.apply_more(result);
                }
                self.chase_notifications_page(next);
            }
            BgEvent::CmailConversations(result) => {
                if let Ok(conversations) = &result {
                    self.cmail_unread_count = conversations.iter().map(|c| c.unread_count).sum();
                }
                if let Some(s) = self.cmail_mut() {
                    s.apply_conversations(result);
                }
            }
            BgEvent::CmailMessages {
                conversation_id,
                initial,
                result,
            } => {
                let ok = result.is_ok();
                if let Some(s) = self.cmail_mut() {
                    s.apply_messages(&conversation_id, initial, result);
                }
                // Only mark read (and refresh the badge) when the thread is first
                // opened / refreshed — not on every scroll-back page, which would
                // needlessly burn the mark-read and list rate limits.
                if ok && initial {
                    self.cmail_seen(conversation_id);
                }
                // New history can carry pictures we have not asked for yet.
                self.ensure_cmail_images_fetched();
            }
            BgEvent::CmailLive {
                conversation_id,
                epoch,
                updates,
            } => {
                // Drop events from a superseded stream (the user has since opened a
                // different conversation or left C-Mail).
                if epoch == self.cmail_stream_epoch.load(Ordering::SeqCst) {
                    let incoming = self
                        .cmail_mut()
                        .is_some_and(|s| s.apply_live_updates(&conversation_id, updates));
                    // The reader is looking at the thread, so what just arrived
                    // is read; otherwise the badge counts mail on screen. Under
                    // another screen it is not seen yet: `pop_screen` marks it
                    // when the reader comes back.
                    if incoming && !matches!(self.screen, Screen::Cmail(_)) {
                        self.cmail_arrived_covered = Some(conversation_id);
                    } else if incoming && self.cmail_read_due != Some(epoch) {
                        self.cmail_read_due = Some(epoch);
                        let tx = self.bg_tx.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(CMAIL_READ_DEBOUNCE).await;
                            let _ = tx.send(BgEvent::CmailReadDue {
                                conversation_id,
                                epoch,
                            });
                        });
                    }
                    // A picture can arrive live too.
                    self.ensure_cmail_images_fetched();
                }
            }
            BgEvent::CmailReadDue {
                conversation_id,
                epoch,
            } => {
                // Only this thread's own timer: one left over from the thread
                // opened before must not cancel the current one's.
                if self.cmail_read_due == Some(epoch) {
                    self.cmail_read_due = None;
                }
                let still_open = epoch == self.cmail_stream_epoch.load(Ordering::SeqCst)
                    && self.cmail_mut().is_some_and(|s| {
                        s.open_conversation_id() == Some(conversation_id.as_str())
                    });
                if still_open {
                    self.cmail_seen(conversation_id);
                }
            }
            BgEvent::CmailTypingLive {
                conversation_id,
                epoch,
                updates,
            } => {
                if epoch == self.cmail_stream_epoch.load(Ordering::SeqCst) {
                    if let Some(s) = self.cmail_mut() {
                        s.apply_typing_presence(&conversation_id, updates);
                    }
                }
            }
            BgEvent::CmailTypingRead {
                conversation_id,
                epoch,
                status,
            } => {
                if epoch == self.cmail_stream_epoch.load(Ordering::SeqCst) {
                    if let Some(s) = self.cmail_mut() {
                        s.apply_typing_status(&conversation_id, &status);
                    }
                }
            }
            BgEvent::CmailTypingSet {
                conversation_id,
                result,
            } => match result {
                Ok(response) => {
                    // The spec is explicit that the cadence and the staleness
                    // window are read off the response, not hard-coded.
                    self.typing.heartbeat = Some(response.heartbeat());
                    if let Some(s) = self.cmail_mut() {
                        s.set_typing_stale_after(&conversation_id, response.stale_after());
                    }
                }
                Err(msg) => {
                    // Nobody needs to be told their typing flag didn't publish;
                    // stop claiming it is live so the next keystroke retries.
                    tracing::debug!(error = %msg, conversation_id, "cmail typing flag failed");
                    if self.typing.published_on(&conversation_id) {
                        self.typing.published = None;
                    }
                }
            },
            BgEvent::CmailStarted { start, result } => {
                let failed = result.as_ref().err().map(|msg| first_line(msg));
                let waiting = held!(self, Cmail, s if s.awaiting_start == Some(start)).is_some();
                let opened = held!(self, Cmail).and_then(|s| s.apply_started(start, result));
                if let (Some(msg), false) = (failed, waiting) {
                    self.warn_toast_unless_signalled(&format!("couldn't start a chat: {msg}"));
                }
                if let Some(conversation_id) = opened {
                    self.spawn_cmail_messages(conversation_id.clone(), None);
                    self.spawn_cmail_stream(conversation_id);
                }
            }
            BgEvent::CmailSent {
                conversation_id,
                content,
                result,
            } => {
                let reload = self.cmail_mut().is_some_and(|s| match result {
                    // `/help` posted nothing (§ Commands), so there is nothing
                    // to reload, and a reload would wipe the reply.
                    Ok(Some(reply)) => {
                        s.finish_command(&conversation_id, &content);
                        s.append_notice(&conversation_id, &reply);
                        false
                    }
                    other => s.finish_send(&conversation_id, &content, other.map(|_| ())),
                });
                if reload {
                    self.spawn_cmail_messages(conversation_id, None);
                }
            }
            BgEvent::CircRooms(result) => {
                if let Some(s) = held!(self, Circ) {
                    s.apply_rooms(result);
                }
                // A deep link may have been waiting on exactly this list.
                self.try_open_pending_circ_room();
            }
            BgEvent::CircMessages {
                room_id,
                initial,
                result,
            } => {
                let ok = result.is_ok();
                if let Some(s) = self.circ_mut() {
                    s.apply_messages(&room_id, initial, result);
                }
                // New history can carry pictures we have not asked for yet.
                self.ensure_circ_images_fetched();
                if ok && initial {
                    self.spawn_circ_mark_read(room_id);
                }
            }
            BgEvent::CircLive {
                room_id,
                epoch,
                updates,
            } => {
                if epoch == self.circ_stream_epoch.load(Ordering::SeqCst) {
                    // Count what arrives while the reader is elsewhere. Done
                    // before the merge, since `apply_live` de-dupes against
                    // history and a re-delivered message is not news.
                    let fresh = if matches!(self.screen, Screen::Circ(_)) {
                        0
                    } else {
                        self.circ_ref()
                            .map_or(0, |s| s.count_unheld(&room_id, &updates))
                    };
                    if let Some(s) = self.circ_mut() {
                        s.apply_live(&room_id, updates);
                    }
                    self.circ_unread = self.circ_unread.saturating_add(fresh);
                }
                self.ensure_circ_images_fetched();
            }
            BgEvent::CircRoomUsers {
                room_id,
                epoch,
                result,
            } => {
                if epoch == self.circ_stream_epoch.load(Ordering::SeqCst) {
                    if let Some(s) = self.circ_mut() {
                        s.apply_room_users(&room_id, result);
                    }
                }
            }
            BgEvent::CircPresenceLive {
                room_id,
                epoch,
                updates,
            } => {
                if epoch == self.circ_stream_epoch.load(Ordering::SeqCst) {
                    if let Some(s) = self.circ_mut() {
                        s.apply_presence_updates(&room_id, updates);
                    }
                }
            }
            BgEvent::CircPresenceBeat {
                room_id,
                epoch,
                response,
            } => {
                if epoch == self.circ_stream_epoch.load(Ordering::SeqCst) {
                    if let Some(s) = self.circ_mut() {
                        s.apply_presence_cadence(&room_id, &response);
                    }
                }
            }
            BgEvent::CircStreamState {
                room_id,
                epoch,
                state,
            } => {
                if epoch == self.circ_stream_epoch.load(Ordering::SeqCst) {
                    if let Some(s) = self.circ_mut() {
                        s.apply_stream_state(&room_id, state);
                    }
                }
            }
            BgEvent::CircMessageDeleted {
                room_id,
                message_id,
                result,
                already_deleted,
            } => {
                if result.is_ok() || already_deleted {
                    if let Some(s) = self.circ_mut() {
                        s.apply_deleted(&room_id, &message_id);
                    }
                }
                match result {
                    Ok(()) => self.toast = Some(Toast::confirmation("message deleted")),
                    Err(msg) => self.warn_toast_unless_signalled(&first_line(&msg)),
                }
            }
            BgEvent::CmailMessageDeleted {
                conversation_id,
                message_id,
                result,
                already_deleted,
            } => {
                if result.is_ok() || already_deleted {
                    if let Some(s) = self.cmail_mut() {
                        s.mark_deleted(&conversation_id, &message_id);
                    }
                }
                match result {
                    Ok(()) => self.toast = Some(Toast::confirmation("message deleted")),
                    Err(msg) => self.warn_toast_unless_signalled(&first_line(&msg)),
                }
            }
            BgEvent::CircMuted { room_id, result } => match result {
                Ok(reply) => {
                    self.toast = Some(Toast::confirmation(first_line(&reply)));
                    // The command changed the stored list, so re-read it rather
                    // than guessing what it now holds.
                    self.spawn_circ_muted_users(room_id);
                }
                Err(msg) => {
                    self.warn_toast_unless_signalled(&format!("mute failed: {}", first_line(&msg)))
                }
            },
            BgEvent::CircMutedUsers { room_id, usernames } => {
                if let Some(s) = self.circ_mut() {
                    s.set_muted_users(&room_id, &usernames);
                }
            }
            BgEvent::CircNickColors(on) => self.apply_nick_colors(on),
            BgEvent::PublicByDefault(on) => self.public_by_default = on,
            BgEvent::CircSent {
                room_id,
                content,
                reply,
                result,
            } => {
                // A command that answers inline posted nothing (§ Commands), so
                // there is nothing new to reload. The reload is an initial load,
                // which replaces the transcript wholesale, and it wiped the reply
                // just appended a round trip after it appeared.
                let posted_nothing = reply.is_some();
                if let Some(reply) = reply {
                    // A slash command answered inline (§ Commands: /help and
                    // the /mute family post nothing and reply in the send
                    // response). This used to be a toast, which put it through
                    // `first_line` — one line, capped at 100 characters, then
                    // gone. /help is a multi-line command list, so that showed
                    // the reader a fragment of the one thing they asked for.
                    // It belongs in the transcript, where it can be read and
                    // scrolled back to.
                    // Through `circ_mut`, like every sibling handler: a reply
                    // that lands while the room is parked or covered used to be
                    // dropped on the floor.
                    if let Some(s) = self.circ_mut() {
                        s.append_notice(&room_id, &reply);
                    }
                }
                // `finish_send` is the ONLY thing that clears the optimistic
                // outgoing row, so missing it while parked left a permanent
                // "sending" ghost and could silently lose the message.
                let reload = self.circ_mut().is_some_and(|s| {
                    if posted_nothing {
                        s.finish_command(&room_id, &content);
                        return false;
                    }
                    s.finish_send(&room_id, &content, result)
                });
                // A mute command typed straight into the composer changes the
                // stored list just as the `m` key does, and nothing is filtered
                // server-side, so the view only follows if we re-read it.
                if is_mute_command(&content) {
                    self.spawn_circ_muted_users(room_id.clone());
                }
                if reload {
                    self.spawn_circ_messages(room_id, None);
                }
            }
            BgEvent::SearchResults(result) => {
                if result.is_ok() {
                    self.offline = false;
                }
                if let Some(s) = held!(self, Search) {
                    s.apply_results(result);
                    let to_check = s.posts_to_check();
                    self.spawn_search_post_checks(to_check);
                }
            }
            BgEvent::SearchPostChecked { post_id, check } => {
                if let Some(s) = held!(self, Search) {
                    s.apply_post_check(post_id, check);
                }
            }
            BgEvent::ProgramsListed {
                epoch,
                more,
                result,
            } => {
                if result.is_ok() {
                    self.offline = false;
                }
                // A page from a superseded query would put rows the current
                // scope or filter excludes under the current header, and hand
                // the list the old query's cursor, sending every later page
                // down the wrong query.
                if epoch != self.programs_epoch.load(Ordering::SeqCst) {
                    return;
                }
                let mut chase = None;
                let mut query = None;
                if let Some(s) = held!(self, Programs) {
                    chase = if more {
                        s.apply_more(result)
                    } else {
                        s.apply_initial(result)
                    };
                    query = Some(s.query());
                }
                // § Browse the Gallery: a filtered page can be empty and still
                // carry a cursor, so an empty listing is not an empty gallery
                // until the cursor runs out.
                if let (Some(before), Some(query)) = (chase, query) {
                    self.spawn_programs(query, Some(before));
                }
            }
            BgEvent::ProgramSourceLoaded { program_id, result } => {
                if result.is_ok() {
                    self.offline = false;
                }
                if let Some(s) = held!(self, Programs) {
                    s.apply_source(&program_id, result);
                }
            }
            // A publish or a recall is a write the reader is waiting on, and an
            // irreversible one in the purge case. It is announced whether or not
            // they are still on the screen that started it: gating the toast on
            // the screen meant that stepping to another section during the round
            // trip lost both the confirmation and, worse, the failure — which
            // `note_api_err` does not toast on its own for an ordinary API
            // error. Only the form bookkeeping and the re-read are screen-local.
            BgEvent::ProgramPublished(result) => {
                let announced = match &result {
                    Ok(message) => Toast::info(message.clone()),
                    Err(msg) => Toast::warning(msg.clone()),
                };
                let mut refresh = None;
                if let Some(s) = held!(self, Programs) {
                    if s.apply_published(result).is_some() {
                        refresh = Some(s.query());
                    }
                }
                self.toast = Some(announced);
                // The listing underneath now has a new release in it.
                if let Some(query) = refresh {
                    self.spawn_programs(query, None);
                }
            }
            BgEvent::ProgramRecalled(result) => {
                let announced = match &result {
                    Ok(message) => Toast::info(message.clone()),
                    Err(msg) => Toast::warning(msg.clone()),
                };
                let mut refresh = None;
                if let Some(s) = held!(self, Programs) {
                    match &result {
                        Ok(_) => refresh = Some(s.query()),
                        // The confirm step set the list loading in advance;
                        // nothing changed, so let it settle back.
                        Err(_) => s.list.loading = false,
                    }
                }
                self.toast = Some(announced);
                if let Some(query) = refresh {
                    self.spawn_programs(query, None);
                }
            }
            BgEvent::ProgramSourceSaved(result) => match result {
                Ok(path) => self.toast = Some(Toast::info(format!("saved to {path}"))),
                Err(msg) => self.toast = Some(Toast::warning(msg)),
            },
            BgEvent::CmailUnread { count, latest_from } => {
                // A successful poll doubles as an online heartbeat, same as the
                // notifications unread poller.
                self.offline = false;
                // Announce genuinely-new mail: the count rose past a prior poll
                // (not the first one, so pre-existing unread at launch is silent)
                // and we're not already looking at that sender's thread.
                let rose = self.cmail_unread_initialized && count > self.cmail_unread_count;
                self.cmail_unread_count = count;
                self.cmail_unread_initialized = true;
                if rose {
                    if let Some(from) = latest_from {
                        let viewing = matches!(
                            &self.screen,
                            Screen::Cmail(s) if s.viewing_conversation_with(&from)
                        );
                        if !viewing {
                            self.toast =
                                Some(Toast::confirmation(format!("✉ new C-Mail from @{from}")));
                            if crate::config::get().cmail_bell {
                                ring_terminal_bell();
                            }
                        }
                    }
                }
            }
            BgEvent::NotificationMarkedRead | BgEvent::AllNotificationsMarked => {
                // Server confirmed the mark; local UI already updated
                // optimistically. Converge on truth with a re-read. It goes out
                // immediately: § Unread Count says marking anything read clears
                // the server's cache, so the poll sees the post-mark figure
                // rather than the stale one it used to have to wait out.
                self.spawn_unread_count_resync();
            }
            BgEvent::NotificationMarkFailed { notification_id } => {
                // Undo the optimistic mark so the UI matches the server.
                if let Some(s) = held!(self, Notifications) {
                    s.unmark_local(&notification_id);
                }
                // The mirror of the optimistic mark, which left a capped figure
                // alone.
                if self.unread_count.exact {
                    self.unread_count.count = self.unread_count.count.saturating_add(1);
                }
                self.warn_toast_unless_signalled("couldn't mark as read");
            }
            BgEvent::AllNotificationsMarkFailed => {
                // We can't reconstruct which were unread, so resync from server.
                self.warn_toast_unless_signalled("couldn't mark all as read");
                if held!(self, Notifications).is_some() {
                    let (filter, types) = self.notification_query();
                    self.spawn_notifications_initial(filter, types);
                }
                self.spawn_unread_count_once();
            }
            BgEvent::BookmarksInitial(result) => {
                if let Some(s) = held!(self, Bookmarks) {
                    s.apply_initial(result);
                }
            }
            BgEvent::BookmarksMore { after, result } => {
                if let Some(s) = held!(self, Bookmarks, s if s.list.next_cursor == after) {
                    s.apply_more(result);
                }
            }
            BgEvent::BookmarkRemoved => {
                // Local state already removed optimistically.
            }
            BgEvent::BookmarkRemoveFailed => {
                // The optimistic removal didn't take; resync the list from server
                // (we discarded the removed item, so we can't re-insert it).
                self.warn_toast_unless_signalled("couldn't remove bookmark");
                if held!(self, Bookmarks).is_some() {
                    self.spawn_bookmarks_initial();
                }
            }
            BgEvent::BookmarkCreated(result) => {
                self.toast = Some(match result {
                    Ok(_) => Toast::confirmation("bookmarked"),
                    Err(msg) => Toast::warning(format!("bookmark failed: {}", first_line(&msg))),
                });
            }
            BgEvent::WatchStatus { post_id, result } => {
                // Passive fetch on open: update the indicator on success, stay
                // quiet on failure (no toast — the key still works).
                if let Ok(watching) = result {
                    if let Some(s) = self.post_detail_mut(&post_id) {
                        s.set_watching(watching);
                    }
                }
            }
            BgEvent::Attendance {
                post_id,
                toggled,
                result,
            } => {
                // The reader may have opened something on top (a reply, a
                // profile) while the call was out; the answer still belongs to
                // the post, or its key stays locked waiting for it.
                let Some(s) = self.post_detail_mut(&post_id) else {
                    return;
                };
                match result {
                    Ok(status) => {
                        let going = status.attending;
                        if s.apply_attendance(Ok(status)) {
                            self.spawn_attendees(post_id, None);
                        }
                        if toggled {
                            self.toast = Some(Toast::confirmation(if going {
                                "you're going"
                            } else {
                                "no longer going"
                            }));
                        }
                    }
                    // A passive fetch that failed says nothing worth a toast;
                    // the block shows why, and `r` retries.
                    Err(msg) if !toggled => {
                        s.apply_attendance(Err(first_line(&msg)));
                    }
                    Err(msg) => {
                        s.attend_pending = false;
                        self.warn_toast_unless_signalled(&msg);
                        // Whatever went wrong, show the server's view again
                        // rather than the reader's guess (a 409 means the event
                        // closed while the screen was open).
                        self.spawn_attendance(&post_id);
                    }
                }
            }
            BgEvent::Attendees {
                post_id,
                more,
                result,
            } => {
                if let Some(s) = self.post_detail_mut(&post_id) {
                    s.apply_attendees(result.map_err(|m| first_line(&m)), more);
                }
            }
            BgEvent::WatchToggled { post_id, result } => match result {
                Ok(watching) => {
                    if let Some(s) = self.post_detail_mut(&post_id) {
                        s.set_watching(watching);
                    }
                    self.toast = Some(Toast::confirmation(if watching {
                        "watching thread"
                    } else {
                        "unwatched thread"
                    }));
                }
                Err(msg) => {
                    // Roll back the optimistic flip from a fresh status fetch so
                    // the indicator can't lie about the server state.
                    self.warn_toast_unless_signalled(&format!(
                        "watch failed: {}",
                        first_line(&msg)
                    ));
                    if self.post_detail_mut(&post_id).is_some() {
                        self.spawn_watch_status(&post_id);
                    }
                }
            },
            BgEvent::PlaybackEnded { token } => {
                // Clear the now-playing bar only if this is still the current
                // track (a superseded track's exit must not clear a newer one).
                // An explicit stop or track switch invalidates the token before
                // this arrives, so a matching token means the track ended on
                // its own — exactly when shuffle should chain to the next one.
                if let Some(ended) = self.now_playing.take_if(|h| h.token == token) {
                    if self.shuffle {
                        // A track that dies quickly without reporting progress
                        // almost certainly failed to resolve (dead link,
                        // yt-dlp error). Both clauses matter: position alone
                        // would also flag a full song played with a broken IPC
                        // socket (position never updates), so wall-clock time
                        // must corroborate. Skipping past one bad track is the
                        // point of chaining; skipping forever through a mass
                        // failure (network down, yt-dlp broken) would spin
                        // mpv in a loop, so give up after a few in a row.
                        if ended.position_secs < SUSPECT_END_SECS
                            && ended.started_at.elapsed() < SUSPECT_WALL_TIME
                        {
                            self.shuffle_suspect_ends += 1;
                            // The link is likely dead for good; stop offering
                            // it (it stays in the seen-set, so refills won't
                            // re-add it either).
                            self.shuffle_pool.remove(&ended.url);
                        } else {
                            self.shuffle_suspect_ends = 0;
                        }
                        if self.shuffle_suspect_ends >= SUSPECT_END_LIMIT {
                            self.shuffle = false;
                            self.toast =
                                Some(Toast::warning("shuffle off: tracks keep failing to play"));
                        } else if self.play_history_pos + 1 < self.play_history.len() {
                            // `<` rewound into the play history: natural ends
                            // replay forward through the remembered sequence
                            // before fresh random picks resume at the tip.
                            self.play_history_pos += 1;
                            let track = self.play_history[self.play_history_pos].clone();
                            self.start_playback_at(track, false);
                            if self.now_playing.is_none() {
                                // Same no-dead-armed-mode rule as the random
                                // chain: a start that bailed will never emit
                                // PlaybackEnded to continue from.
                                self.shuffle = false;
                                self.toast =
                                    Some(Toast::warning("shuffle off: couldn't start playback"));
                            }
                        } else {
                            self.shuffle_advance(Some(&ended.url));
                        }
                    }
                }
            }
            BgEvent::ShuffleTracks { epoch, result } => {
                // A walk from a superseded shuffle generation (logout, or the
                // mode toggled off and the bookkeeping reset) must not touch
                // the pool — mirrors the topics warm-up's epoch guard.
                if epoch != self.shuffle_epoch.load(Ordering::SeqCst) {
                    return;
                }
                match result {
                    Ok((tracks, cursor)) => {
                        let added = self.shuffle_pool.add_tracks(tracks);
                        self.shuffle_pool.finish_refill(added, cursor);
                        // The play-on-arrival latch: shuffle wanted a track
                        // while the pool was empty. Don't hijack a track the
                        // user has started by hand in the meantime.
                        if std::mem::take(&mut self.shuffle_pool.pending_play)
                            && self.shuffle
                            && self.now_playing.is_none()
                        {
                            self.shuffle_advance(None);
                        }
                    }
                    Err(_) => {
                        self.shuffle_pool.fetch_inflight = false;
                        let was_pending = std::mem::take(&mut self.shuffle_pool.pending_play);
                        // We promised music we can't deliver; don't leave a
                        // silent mode armed — and when the mode does flip off,
                        // say so unconditionally (warn_toast_unless_signalled
                        // can be swallowed by a rate-limit/offline toast,
                        // which is exactly when this path fires).
                        if was_pending && self.now_playing.is_none() {
                            self.shuffle = false;
                            self.toast = Some(Toast::warning("shuffle off: couldn't fetch tracks"));
                        } else {
                            self.warn_toast_unless_signalled("shuffle: couldn't fetch tracks");
                        }
                    }
                }
            }
            BgEvent::PlaybackProgress {
                token,
                position_secs,
                duration_secs,
            } => {
                // Ignore progress from a superseded track (token mismatch).
                if let Some(h) = self.now_playing.as_mut() {
                    if h.token == token {
                        h.position_secs = position_secs;
                        h.duration_secs = duration_secs;
                    }
                }
            }
            BgEvent::TopicsPrefetched {
                epoch,
                topics,
                complete,
            } => {
                // Ignore pages from a warm-up that a refresh has superseded.
                if epoch == self.topics_epoch.load(Ordering::SeqCst) {
                    self.topics_cache.extend(topics);
                    if complete {
                        self.topics_complete = true;
                    }
                    if let Some(s) = held!(self, Topics) {
                        s.set_topics(self.topics_cache.clone(), self.topics_complete);
                    }
                }
            }
            BgEvent::TopicPrefsLoaded { epoch, .. } if epoch != self.topic_prefs_epoch => {
                // Loaded for an account that has since logged out.
            }
            BgEvent::TopicPrefsLoaded { result, .. } => match result {
                Ok((follows, mutes)) => {
                    self.topic_follows = follows;
                    self.topic_mutes = mutes;
                    self.topic_prefs_loaded = true;
                    self.topic_prefs_known = true;
                    self.push_topic_prefs();
                }
                Err(msg) => {
                    // Allow a retry next time the section opens / on refresh.
                    self.topic_prefs_loaded = false;
                    tracing::warn!(error = %msg, "topic prefs load failed");
                }
            },
            BgEvent::TopicPrefsSaved(result) => {
                self.topic_prefs_saving = false;
                match result {
                    Ok(()) => self.save_topic_prefs(),
                    Err(msg) => {
                        // The optimistic toggle didn't persist: resync from the
                        // server, and take no more toggles until it answers.
                        self.warn_toast_unless_signalled("couldn't update topic");
                        tracing::warn!(error = %msg, "topic prefs save failed");
                        self.topic_prefs_unsaved = (false, false);
                        self.topic_prefs_known = false;
                        self.topic_prefs_loaded = false;
                        self.load_topic_prefs();
                    }
                }
            }
            BgEvent::TopicFeedInitial { slug, result } => {
                if let Ok((entries, _)) = &result {
                    self.shuffle_pool.harvest(entries);
                }
                if let Some(s) = held!(self, TopicFeed, s if s.slug == slug) {
                    s.apply_initial(result);
                }
            }
            BgEvent::TopicFeedMore {
                slug,
                after,
                result,
            } => {
                if let Ok((entries, _)) = &result {
                    self.shuffle_pool.harvest(entries);
                }
                if let Some(s) =
                    held!(self, TopicFeed, s if s.slug == slug && s.list.next_cursor == after)
                {
                    s.apply_more(result);
                }
            }
            BgEvent::DetailRepliesInitial { post_id, result } => {
                // Guard against a stale reply page landing on a different post
                // (open A, pop, open B before A's replies arrive).
                if let Some(s) = self.post_detail_mut(&post_id) {
                    s.apply_replies_initial(result);
                }
                // The replies (and so their images) are now known — fetch them.
                self.ensure_detail_images_fetched();
            }
            BgEvent::DetailRepliesMore {
                post_id,
                after,
                result,
            } => {
                if let Some(s) = held!(self, PostDetail, s if s.entry.post_id == post_id && s.next_replies_cursor == after)
                {
                    s.apply_replies_more(result);
                }
                self.ensure_detail_images_fetched();
            }
            BgEvent::OpenPostDetail { nav, .. }
                if nav != self.nav || self.screen.accepts_text_input() => {}
            BgEvent::OpenPostDetail {
                result,
                highlight_reply_id,
                ..
            } => match result {
                Ok(entry) => {
                    self.shuffle_pool.harvest(std::slice::from_ref(&entry));
                    self.enter_post_detail(entry, highlight_reply_id);
                }
                Err(msg) => {
                    // Don't swallow it: a notification pointing at a missing /
                    // non-post target would otherwise look like a dead key.
                    tracing::warn!(error = %msg, "open-post-detail fetch failed");
                    self.warn_toast_unless_signalled("couldn't open that post");
                }
            },
            BgEvent::UnreadCount(epoch, n) => {
                if epoch != self.unread_epoch.load(Ordering::SeqCst) {
                    return;
                }
                // A successful poll doubles as an online heartbeat.
                self.offline = false;
                self.unread_count = n;
                // The screen keeps its own copy so its status line can say how
                // much is unread beyond the page on show, which is what a
                // "mark all as read" that hit the 5,000 ceiling looks like.
                if let Some(s) = held!(self, Notifications) {
                    s.set_unread_count(n);
                }
            }
            BgEvent::ProfileUser { target, result } => {
                if let Some(s) = held!(self, Profile, s if s.shows(&target)) {
                    s.apply_user(result);
                    // If the user just loaded and we're on a non-Info tab, kick off its fetch.
                    if let Some(u) = s.user.clone() {
                        let username = u.username.clone();
                        let user_id = Some(u.id.clone());
                        let tab = s.tab;
                        if tab != ProfileTab::Info {
                            self.spawn_profile_tab_fetch(tab, username, user_id, None, target);
                        }
                    }
                }
            }
            BgEvent::ProfilePosts {
                target,
                after,
                result,
            } => {
                if let Ok((entries, _)) = &result {
                    self.shuffle_pool.harvest(entries);
                }
                if let Some(s) = held!(self, Profile, s if s.shows(&target)) {
                    if after.is_none() {
                        s.posts.apply_initial(result);
                    } else if s.posts.next_cursor == after {
                        s.posts.apply_more(result);
                    }
                }
            }
            BgEvent::ProfileReplies {
                target,
                after,
                result,
            } => {
                if let Some(s) = held!(self, Profile, s if s.shows(&target)) {
                    if after.is_none() {
                        s.replies.apply_initial(result);
                    } else if s.replies.next_cursor == after {
                        s.replies.apply_more(result);
                    }
                }
            }
            BgEvent::ProfileFollowers {
                target,
                after,
                result,
            } => {
                if let Some(s) = held!(self, Profile, s if s.shows(&target)) {
                    if after.is_none() {
                        s.followers.apply_initial(result);
                    } else if s.followers.next_cursor == after {
                        s.followers.apply_more(result);
                    }
                }
            }
            BgEvent::ProfileFollowing {
                target,
                after,
                result,
            } => {
                if let Some(s) = held!(self, Profile, s if s.shows(&target)) {
                    if after.is_none() {
                        s.following.apply_initial(result);
                    } else if s.following.next_cursor == after {
                        s.following.apply_more(result);
                    }
                }
            }
            BgEvent::ProfileGuilds { target, result } => {
                if let Some(s) = held!(self, Profile, s if s.shows(&target)) {
                    s.apply_guilds(result);
                }
            }
            BgEvent::ProfileFollowToggled { target, result } => {
                // Only on the profile it was for: anywhere else it would hand
                // that person's follow id to whoever is on screen.
                if let Some(s) = held!(self, Profile, s if s.shows(&target)) {
                    s.follow_action_pending = false;
                    match result {
                        Ok(new_follow_id) => {
                            if let Some(u) = &mut s.user {
                                if let Some(fid) = new_follow_id {
                                    u.follow_id = Some(fid);
                                    u.is_following = Some(true);
                                    u.followers_count =
                                        u.followers_count.map(|c| c.saturating_add(1));
                                } else {
                                    u.follow_id = None;
                                    u.is_following = Some(false);
                                    u.followers_count =
                                        u.followers_count.map(|c| c.saturating_sub(1));
                                }
                            }
                        }
                        Err(msg) => {
                            tracing::warn!(error = msg, "follow toggle failed");
                            s.user_error = Some(msg);
                        }
                    }
                }
            }
            BgEvent::ProfileUpdated { form, result } => {
                let updated = match (form, result) {
                    (Some(form), result) => self.settle_form(form, result),
                    (None, Ok(user)) => Some(user),
                    (None, Err(msg)) => {
                        // A pin/unpin from the profile failed: warn, and resync
                        // the marker from the server.
                        tracing::warn!(error = %msg, "pin update failed");
                        self.warn_toast_unless_signalled("couldn't update pin");
                        if held!(self, Profile, p if p.is_self).is_some() {
                            self.spawn_profile_user_me();
                        }
                        None
                    }
                };
                // Always the signed-in user's own record (an edit or a pin), so
                // it only ever replaces the own profile.
                if let (Some(user), Some(p)) = (updated, held!(self, Profile, p if p.is_self)) {
                    p.user = Some(user);
                    p.loading_user = false;
                    p.user_error = None;
                }
            }
            BgEvent::EntryCreated { form, result } => {
                let created = self.settle_form(form, result);
                if let Some((_post_id, slug)) = created {
                    if held!(self, Feed).is_some() {
                        self.spawn_feed_initial();
                    }
                    // Echo the stored slug so the user sees any collision suffix.
                    self.toast = Some(match slug {
                        Some(s) => Toast::confirmation(format!("posted · /{s}")),
                        None => Toast::confirmation("posted"),
                    });
                }
            }
            BgEvent::ReplyCreated {
                form,
                post_id,
                result,
            } => {
                // Refresh the thread's replies, and the watch indicator with
                // them: § Create Reply auto-watches the thread (unless
                // `autoWatchOnReply` is off, which only the server knows), so
                // `w` must not keep offering to watch what the reply just
                // watched.
                if self.settle_form(form, result).is_some()
                    && self.post_detail_mut(&post_id).is_some()
                {
                    self.spawn_detail_replies_initial(&post_id);
                    self.spawn_watch_status(&post_id);
                }
            }
            BgEvent::EntryDeleted { post_id, result } => match result {
                Ok(()) => {
                    // The deleted post only, wherever it is: the reader may
                    // have opened another meanwhile.
                    if matches!(&self.screen, Screen::PostDetail(s) if s.entry.post_id == post_id) {
                        self.pop_screen();
                    }
                    self.back_stack.retain(
                        |s| !matches!(s, Screen::PostDetail(s) if s.entry.post_id == post_id),
                    );
                    if held!(self, Feed).is_some() {
                        self.spawn_feed_initial();
                    }
                }
                Err(msg) => {
                    if let Some(s) = self.post_detail_mut(&post_id) {
                        s.error = Some(format!("delete failed: {msg}"));
                    } else {
                        self.warn_toast_unless_signalled(&format!(
                            "delete failed: {}",
                            first_line(&msg)
                        ));
                    }
                }
            },
            BgEvent::EntryEdited { form, edit, result } => {
                if let Some(post_id) = self.settle_form(form, result) {
                    // The PATCH answers with an id, not the entry, so fold the
                    // patch in for an instant read and re-read for the truth
                    // (the same shape as the profile update path).
                    let refetch = self
                        .post_detail_mut(&post_id)
                        .is_some_and(|s| s.apply_entry_edit(&edit));
                    // A changed event can reopen attendance (a start moved
                    // into the future), so the count and `open` are re-read.
                    if refetch {
                        self.spawn_attendance(&post_id);
                    }
                    // An edit can lift a content warning or change the image,
                    // and either way the picture now on show may never have
                    // been fetched.
                    self.ensure_detail_images_fetched();
                    self.spawn_entry_refresh(post_id);
                    self.toast = Some(Toast::confirmation("saved"));
                }
            }
            BgEvent::ReplyEdited {
                form,
                content,
                result,
            } => {
                if let Some(reply_id) = self.settle_form(form, result) {
                    let stale = held!(self, PostDetail).and_then(|s| {
                        let shown = s.apply_reply_edit(&reply_id, content);
                        (!shown).then(|| s.entry.post_id.clone())
                    });
                    // The reply isn't on the page we're looking at (or we left
                    // it), so re-read rather than show stale text.
                    if let Some(post_id) = stale {
                        self.spawn_detail_replies_initial(&post_id);
                    }
                    self.toast = Some(Toast::confirmation("saved"));
                }
            }
            BgEvent::EntryRefreshed { post_id, result } => match result {
                Ok(fresh) => self.apply_refreshed_entry(&post_id, fresh),
                Err(msg) => {
                    // The edit itself succeeded; only the re-read failed, so the
                    // locally-folded text stands until the next refresh.
                    tracing::debug!(error = %msg, post_id, "entry re-read after edit failed");
                }
            },
            BgEvent::Flagged(result) => {
                self.toast = Some(match result {
                    // Reporting is idempotent: a repeat is a success, just a
                    // quieter one to announce (§ Flag an Entry).
                    Ok(response) if response.is_new() => Toast::confirmation("reported"),
                    Ok(_) => Toast::confirmation("already reported"),
                    Err(msg) => Toast::warning(format!("report failed: {}", first_line(&msg))),
                });
            }
            BgEvent::Poked(result) => {
                // Clear it wherever the profile is, not just when it happens to
                // be on top. A poke fired and then covered (opening the target's
                // post, say) would otherwise come back from the back stack still
                // claiming "poke pending…" for the rest of the session.
                for screen in std::iter::once(&mut self.screen).chain(self.back_stack.iter_mut()) {
                    if let Screen::Profile(s) = screen {
                        s.poke_pending = false;
                    }
                }
                self.toast = Some(match result {
                    Ok(poke) => Toast::confirmation(format!("poked @{}", poke.username)),
                    Err(msg) => Toast::warning(format!("poke failed: {}", first_line(&msg))),
                });
            }
            BgEvent::VerificationResent(result) => {
                self.toast = Some(match result {
                    Ok(true) => Toast::confirmation("verification email sent · check your inbox"),
                    Ok(false) => Toast::warning("the server didn't send a verification email"),
                    Err(msg) => Toast::warning(format!("resend failed: {}", first_line(&msg))),
                });
            }
            BgEvent::ViewerIdentity(user_id) => {
                if let Some(s) = self.circ_mut() {
                    s.set_viewer_user_id(user_id.clone());
                }
                self.viewer_user_id = Some(user_id);
            }
            BgEvent::NotesInitial(result) => {
                if let Some(s) = held!(self, Journal) {
                    s.apply_initial(result);
                }
            }
            BgEvent::NotesMore { after, result } => {
                if let Some(s) = held!(self, Journal, s if s.next_cursor == after) {
                    s.apply_more(result);
                }
            }
            BgEvent::NoteRevisions {
                note_id,
                more,
                result,
            } => {
                if let Some(s) = held!(self, Journal) {
                    s.apply_revisions(note_id, result, more);
                }
            }
            BgEvent::NoteSaved { form, result } => {
                if self.settle_form(form, result).is_some() && held!(self, Journal).is_some() {
                    self.spawn_notes_initial();
                }
            }
            BgEvent::NoteDeleted(Ok(())) => {
                // Already removed optimistically; no further action.
            }
            BgEvent::NoteDeleted(Err(msg)) => {
                // The note was taken off the list before the request went out.
                // A refusal used to be logged and nothing else, so the reader
                // believed a private note was gone that still exists. Say so,
                // and re-read the journal to put it back.
                self.warn_toast_unless_signalled(&format!(
                    "couldn't delete the note: {}",
                    first_line(&msg)
                ));
                if held!(self, Journal).is_some() {
                    self.spawn_notes_initial();
                }
            }
            BgEvent::SettingsLoaded(result) => {
                // The save's own reply may leave the field out (see
                // `SettingsSaved`), so this is where a new choice is certain.
                if let Some(on) = result.as_ref().ok().and_then(|s| s.color_nicknames) {
                    self.apply_nick_colors(on);
                }
                if let Some(s) = held!(self, Settings) {
                    s.apply_loaded(result);
                }
            }
            BgEvent::SettingsSaved(result) => match result {
                Ok(s) => {
                    // A room parked behind the settings screen should show the
                    // new choice the moment the reader goes back to it. Only when
                    // the response names the field: § Settings does not document
                    // the PATCH reply, and reading an absent field as "off" would
                    // turn website colours off over an unrelated save.
                    if let Some(on) = s.color_nicknames {
                        self.apply_nick_colors(on);
                    }
                    // Not applied to the screen: an undocumented reply that
                    // carries only some fields would put every other row back
                    // to its default, and the next toggle would be computed
                    // from the wrong value. The screen keeps what the reader
                    // set, and the settings are re-read (an unlimited GET).
                    if let Some(screen) = held!(self, Settings) {
                        screen.finish_submit(Ok(()));
                        self.spawn_settings_load();
                    }
                }
                Err(msg) => {
                    if let Some(screen) = held!(self, Settings) {
                        screen.finish_submit(Err(msg));
                    }
                }
            },
            BgEvent::GuildsInitial(result) => {
                if let Some(s) = held!(self, Guilds) {
                    s.apply_initial(result);
                }
            }
            BgEvent::GuildsMore { after, result } => {
                if let Some(s) = held!(self, Guilds, s if s.list.next_cursor == after) {
                    s.apply_more(result);
                }
            }
            BgEvent::GuildInfo { slug, result } => {
                if let Some(s) = held!(self, Guild, s if s.slug == slug) {
                    s.apply_guild(result);
                }
            }
            BgEvent::GuildThreadsInitial { slug, result } => {
                if let Some(s) = held!(self, Guild, s if s.slug == slug) {
                    s.apply_threads_initial(result);
                }
            }
            BgEvent::GuildThreadsMore {
                slug,
                after,
                result,
            } => {
                if let Some(s) =
                    held!(self, Guild, s if s.slug == slug && s.threads_cursor == after)
                {
                    s.apply_threads_more(result);
                }
            }
            BgEvent::GuildMembersInitial { slug, result } => {
                if let Some(s) = held!(self, Guild, s if s.slug == slug) {
                    s.apply_members_initial(result);
                }
            }
            BgEvent::GuildMembersMore {
                slug,
                after,
                result,
            } => {
                if let Some(s) =
                    held!(self, Guild, s if s.slug == slug && s.members_cursor == after)
                {
                    s.apply_members_more(result);
                }
            }
            BgEvent::GuildJoined { slug, result } => {
                let ok = result.is_ok();
                if let Some(s) = held!(self, Guild, s if s.slug == slug) {
                    s.apply_joined(result);
                }
                // The screen patched its own copy so the prompts read right at
                // once; this is what makes them right, since only the server
                // knows whether that join spent an apprenticeship slot.
                if ok {
                    self.spawn_own_guilds();
                }
            }
            BgEvent::GuildLeft { slug, result } => {
                let ok = result.is_ok();
                if let Some(s) = held!(self, Guild, s if s.slug == slug) {
                    s.apply_left(result);
                }
                if ok {
                    self.spawn_own_guilds();
                }
            }
            BgEvent::GuildPromoted { slug, result } => {
                let ok = result.is_ok();
                if let Some(s) = held!(self, Guild, s if s.slug == slug) {
                    s.apply_promoted(result);
                }
                if ok {
                    self.spawn_own_guilds();
                }
            }
            BgEvent::OwnGuilds(result) => {
                if let Ok(guilds) = &result {
                    self.own_guilds = Some(guilds.clone());
                }
                // Straight on to the open guild screen too: it is the one place
                // the list changes what the keys offer, and waiting for the next
                // open would leave a stale prompt in front of the user who just
                // caused the change.
                if let Some(s) = held!(self, Guild) {
                    s.apply_own_guilds(result);
                }
            }
            BgEvent::GuildThreadCreated { form, slug, result } => {
                if self.settle_form(form, result).is_some() {
                    // Reload the guild that got the thread, if it is open.
                    if let Some(s) = held!(self, Guild, s if s.slug == slug) {
                        s.show_threads_loading();
                        self.spawn_guild_tab_initial(&slug, GuildTab::Threads);
                    }
                }
            }
            BgEvent::ImageFetched { owner, url, result } => {
                self.images_in_flight
                    .set(self.images_in_flight.get().saturating_sub(1));
                self.apply_fetched_image(owner, url, result);
                // Only a few go out at a time, so each that lands makes room
                // for the next.
                self.ensure_images_fetched();
            }
        }
    }

    fn apply_fetched_image(
        &mut self,
        owner: ImageOwner,
        url: String,
        result: Result<Vec<u8>, String>,
    ) {
        match result {
            Ok(bytes) => {
                // Cache on whichever screen asked; the render pass decodes
                // and overlays once the gap is on screen. If the user
                // navigated away the owner won't match and the bytes are
                // simply dropped.
                // cIRC first and through `circ_mut`, because a room can be
                // parked or covered while its picture is still downloading.
                // Dropping the bytes there was permanent: the URL is marked
                // requested at hand-out and never offered again.
                if let ImageOwner::CircRoom(room_id) = &owner {
                    let room_id = room_id.clone();
                    if let Some(s) = self.circ_mut() {
                        if s.open_room_id() == Some(room_id.as_str()) {
                            s.cache_image_bytes(url, bytes);
                        }
                    }
                    return;
                }
                // Wherever the owning screen is, on top or under a pushed
                // one: opening a post from the feed, or composing a reply
                // over a post, used to drop these bytes for good, since the
                // URL was already marked requested and is never offered
                // again, leaving a blank band.
                match self.image_owner_screen(&owner) {
                    Some(Screen::PostDetail(s)) => s.cache_image_bytes(url, bytes),
                    Some(Screen::Cmail(s)) => s.cache_image_bytes(url, bytes),
                    Some(Screen::Feed(s)) => s.cache_image_bytes(url, bytes),
                    _ => {}
                }
            }
            Err(msg) => {
                // Tell the screen, or the reserved band stays blank forever:
                // the row count is held open for a picture that will never
                // arrive, and the `[image]` chip is suppressed because one is
                // nominally being drawn, so the reader gets an unexplained
                // hole in the conversation.
                tracing::debug!(error = msg, url = %url, "image fetch failed");
                match &owner {
                    ImageOwner::CircRoom(_) => {
                        if let Some(s) = self.circ_mut() {
                            s.note_image_failed(&url);
                        }
                    }
                    _ => match self.image_owner_screen(&owner) {
                        Some(Screen::Cmail(s)) => s.note_image_failed(&url),
                        Some(Screen::Feed(s)) => s.note_image_failed(&url),
                        Some(Screen::PostDetail(s)) => s.note_image_failed(&url),
                        _ => {}
                    },
                }
            }
        }
    }

    /// The screen an image fetch was made for, on top or anywhere in the back
    /// stack. cIRC is not here: it goes through [`Self::circ_mut`], which also
    /// reaches a room parked behind another section.
    fn image_owner_screen(&self, owner: &ImageOwner) -> Option<&Screen> {
        std::iter::once(&self.screen)
            .chain(self.back_stack.iter().rev())
            .find(|screen| match (owner, screen) {
                (ImageOwner::Post(post_id), Screen::PostDetail(s)) => s.entry.post_id == *post_id,
                (ImageOwner::CmailConversation(id), Screen::Cmail(s)) => {
                    s.open_conversation_id() == Some(id.as_str())
                }
                (ImageOwner::Feed, Screen::Feed(_)) => true,
                _ => false,
            })
    }

    // Navigation helpers ------------------------------------------------------

    /// The post-detail screen for `post_id`, on top or under other screens.
    fn post_detail_mut(&mut self, post_id: &str) -> Option<&mut PostDetailScreen> {
        held!(self, PostDetail, s if s.entry.post_id == post_id)
    }

    /// Mark that the reader has gone somewhere, or asked to. A post still on
    /// its way for an older mark is not opened.
    fn next_nav(&mut self) -> u64 {
        self.nav += 1;
        self.nav
    }

    /// Keep a form that is left while it is being sent. See [`Self::unsent`].
    fn keep_if_sending(&mut self, left: Screen) {
        if left.form().is_some_and(|(_, sending)| sending) {
            self.unsent.push(left);
        }
    }

    /// Apply a submit's result to the form it came from, wherever that is by
    /// now, and hand back what it created. Closing "the compose screen on top"
    /// closed whichever draft had been opened since.
    fn settle_form<T>(&mut self, form: u64, result: Result<T, String>) -> Option<T> {
        let msg = match result {
            Ok(created) => {
                self.close_form(form);
                return Some(created);
            }
            Err(msg) => msg,
        };
        let is_it = |s: &&mut Screen| s.form().is_some_and(|(id, _)| id == form);
        if is_it(&&mut self.screen) {
            self.screen.finish_form(Err(msg));
            return None;
        }
        let held = self
            .back_stack
            .iter_mut()
            .chain(&mut self.unsent)
            .find(is_it);
        let short = first_line(&msg);
        self.toast = Some(Toast::warning(if held.is_some() {
            format!("not sent: {short} · open it again to get your text back")
        } else {
            format!("not sent: {short}")
        }));
        if let Some(held) = held {
            held.finish_form(Err(msg));
        }
        None
    }

    /// Close the form with this id, whether it is on top, covered or left.
    fn close_form(&mut self, form: u64) {
        let is_it = |s: &Screen| s.form().is_some_and(|(id, _)| id == form);
        self.unsent.retain(|s| !is_it(s));
        if is_it(&self.screen) {
            self.screen.finish_form(Ok(()));
            self.pop_screen();
        }
        self.back_stack.retain(|s| !is_it(s));
    }

    /// Open a form again that was left while being sent and then refused, in
    /// place of a blank one.
    fn reopen_unsent(&mut self, is_it: impl Fn(&Screen) -> bool) -> bool {
        let Some(i) = self.unsent.iter().position(|s| s.holds_draft() && is_it(s)) else {
            return false;
        };
        let form = self.unsent.remove(i);
        self.push_screen(form);
        self.toast = Some(Toast::confirmation("your unsent text is back"));
        true
    }

    /// [`Self::reopen_unsent`] for a compose form about the same thing.
    fn reopen_unsent_compose(&mut self, kind: &ComposeKind) -> bool {
        self.reopen_unsent(|s| matches!(s, Screen::Compose(c) if c.kind.same_target(kind)))
    }

    fn push_screen(&mut self, new: Screen) {
        self.next_nav();
        let prev = std::mem::replace(&mut self.screen, new);
        self.back_stack.push(prev);
    }

    fn pop_screen(&mut self) {
        self.next_nav();
        if let Some(prev) = self.back_stack.pop() {
            let left = std::mem::replace(&mut self.screen, prev);
            self.keep_if_sending(left);
            if let Screen::Cmail(s) = &self.screen {
                let arrived = self.cmail_arrived_covered.take();
                if arrived.is_some() && arrived.as_deref() == s.open_conversation_id() {
                    self.spawn_cmail_mark_read(arrived.unwrap_or_default());
                }
            }
            // Only the screen on top fetches, so what it learned of while
            // covered is still to be asked for.
            self.ensure_images_fetched();
        }
        // Pop from the bottom of the stack (a root screen) is a no-op now;
        // the user picks Quit explicitly from the menu instead.
    }

    /// Clear session state and return to the login screen. Used by the menu's
    /// `Logout` action (also reachable when an API call repeatedly fails and the
    /// user wants to bail).
    async fn logout(&mut self) {
        // Take our presence and typing flag down while the tokens still work.
        self.broadcast_teardown().await;
        self.client.clear_tokens().await;
        // Nothing asked for by this account may reach the next one.
        self.bg_tx.end_login();
        self.stop_session_tasks();
        self.images_in_flight.set(0);
        if let Err(e) = crate::session::Session::clear() {
            tracing::warn!(error = %e, "session clear failed");
        }
        // Stop any music so it doesn't keep playing on the login screen, and
        // drop shuffle's session-scoped state with it (the pool was built from
        // this account's view of the feed). The epoch bump cancels any
        // in-flight refill walk so its result can't repopulate the cleared
        // pool after (re-)login.
        self.player_stop();
        // A parked room belongs to the session that opened it.
        self.drop_parked_circ();
        self.shuffle = false;
        self.shuffle_pool.clear();
        self.shuffle_epoch.fetch_add(1, Ordering::SeqCst);
        self.play_history.clear();
        self.play_history_pos = 0;
        self.back_stack.clear();
        self.unsent.clear();
        self.drafts = None;
        self.next_nav();
        self.current_root = None;
        // A room link followed by this account means nothing to the next.
        self.circ_return_to = None;
        self.pending_circ_room = None;
        // The whole figure, so the next account's first frame can't inherit a
        // capped "99+" badge from this one.
        self.unread_count = UnreadCount::default();
        self.cmail_unread_count = 0;
        self.cmail_arrived_covered = None;
        self.cmail_read_due = None;
        // Guild membership is per-account, so the next session re-reads it.
        self.own_guilds = None;
        // A fresh login re-primes the "new mail" baseline, so pre-existing unread
        // for the next account doesn't toast on its first poll.
        self.cmail_unread_initialized = false;
        // Tear down any live message streams so they can't outlive the session.
        self.cmail_stream_epoch.fetch_add(1, Ordering::SeqCst);
        self.circ_stream_epoch.fetch_add(1, Ordering::SeqCst);
        self.viewer_user_id = None;
        self.email_unverified = false;
        self.offline = false;
        self.toast = None;
        // Invalidate the topics warm-up: bump the epoch so any in-flight prefetch
        // bails (and its pages are dropped) instead of 401-spinning, and drop the
        // cache so the next login re-warms fresh rather than showing stale data.
        self.topics_epoch.fetch_add(1, Ordering::SeqCst);
        self.topics_cache.clear();
        self.topics_complete = false;
        // Follows and mutes are this account's. Kept, the next account's Topics
        // screen showed them, never reloaded, and its first toggle PATCHed this
        // account's whole list over its own.
        self.topic_follows.clear();
        self.topic_mutes.clear();
        self.topic_prefs_loaded = false;
        self.topic_prefs_known = false;
        self.public_by_default = false;
        self.topic_prefs_saving = false;
        self.topic_prefs_unsaved = (false, false);
        self.topic_prefs_epoch = self.topic_prefs_epoch.wrapping_add(1);
        let email = self.last_email.clone();
        self.screen = Screen::Login(LoginScreen::new(email));
    }

    // Published activity -------------------------------------------------------

    /// Enter a room: leave the previous one, start its tasks, reset the badge.
    ///
    /// Shared by the room list's Enter key and by a notification deep link, so
    /// the two cannot drift into opening rooms differently.
    fn enter_circ_room(&mut self, room_id: String) {
        let previous = self.live_circ_room.replace(room_id.clone());
        self.leave_circ_presence(previous);
        self.circ_unread = 0;
        if let Screen::Circ(s) = &mut self.screen {
            s.open_room(&room_id);
            if let Some(user_id) = self.viewer_user_id.clone() {
                s.set_viewer_user_id(user_id);
            }
        }
        // Walking into a room is activity, so the first heartbeat doesn't
        // report an hour-old keystroke and read as idle.
        self.circ_activity_ms.store(now_millis(), Ordering::Relaxed);
        self.spawn_circ_messages(room_id.clone(), None);
        self.spawn_circ_room_watch(room_id.clone());
        self.spawn_circ_muted_users(room_id);
    }

    /// Open a cIRC room named by a `chat_mention`, remembering where we came
    /// from so `Esc` goes back there rather than to the room list.
    ///
    /// The room list may not be loaded yet, and on a cold start it certainly is
    /// not, so the slug is stashed and consumed once the list arrives. Anything
    /// that fails along the way (no such room, the list never loads) simply
    /// leaves the reader on the room list, which is a fair place to be.
    fn circ_deep_link(&mut self, room_slug: String) {
        if self.keeps_a_draft() {
            return;
        }
        self.circ_return_to = self.current_root;
        // Armed *before* `goto_root`, because that now clears a stale origin
        // whenever cIRC is reached any other way, and would otherwise wipe the
        // one this link just set.
        self.pending_circ_room = Some(room_slug.clone());
        self.goto_root(RootKind::Circ);
        // Resuming a parked room would ignore the link entirely, so a deep link
        // always goes to the room it names.
        if let Screen::Circ(s) = &self.screen {
            if s.open_room_id() == Some(room_slug.as_str()) {
                return;
            }
        }
        // `goto_root` has already consumed `parked_circ` by this point, so the
        // old drop-and-reload block here was dead code and the stated invariant
        // "a deep link always goes to the room it names" did not hold. Check the
        // *resumed* screen instead: if it came back into some other room, leave
        // it properly before following the link.
        let resumed_other = matches!(
            &self.screen,
            Screen::Circ(s) if s.open_room_id().is_some_and(|id| id != room_slug)
        );
        if resumed_other {
            let leaving = self.live_circ_room.take();
            self.leave_circ_presence(leaving);
            self.drop_parked_circ();
            self.screen = Screen::Circ(CircScreen::new());
            self.spawn_circ_rooms();
        }
        self.try_open_pending_circ_room();
    }

    /// Enter the stashed deep-link room, if its slug is in the loaded list.
    fn try_open_pending_circ_room(&mut self) {
        let Some(slug) = self.pending_circ_room.clone() else {
            return;
        };
        let (loaded, known) = match &self.screen {
            Screen::Circ(s) => (
                s.rooms.loaded,
                s.rooms.items.iter().any(|r| r.room_id() == slug),
            ),
            _ => (false, false),
        };
        if !known {
            // Disarm once the list has actually arrived and does not contain it.
            // Left armed, a link to a room that no longer exists would fire on
            // any later room-list load for the rest of the session, yanking the
            // reader into a room they never asked for.
            if loaded {
                self.pending_circ_room = None;
                self.circ_return_to = None;
            }
            return;
        }
        self.pending_circ_room = None;
        self.enter_circ_room(slug);
    }

    /// Really let go of a cIRC room: stop its tasks and forget it.
    ///
    /// The counterpart to parking. Used when the reader leaves the room itself
    /// rather than the tab, and on logout.
    fn drop_parked_circ(&mut self) {
        self.parked_circ = None;
        self.live_circ_room = None;
        self.circ_unread = 0;
        self.circ_stream_epoch.fetch_add(1, Ordering::SeqCst);
    }

    /// Mail in `conversation_id` has been shown: mark it read, or, while another
    /// screen covers the thread, remember to when the reader is back on it.
    fn cmail_seen(&mut self, conversation_id: String) {
        if matches!(self.screen, Screen::Cmail(_)) {
            self.spawn_cmail_mark_read(conversation_id);
        } else {
            self.cmail_arrived_covered = Some(conversation_id);
        }
    }

    /// The C-Mail screen, on top or under a pushed one (the `Ctrl+E` editor, a
    /// profile). C-Mail is never parked, so there is no third place to look,
    /// unlike [`Self::circ_mut`].
    fn cmail_mut(&mut self) -> Option<&mut CmailScreen> {
        held!(self, Cmail)
    }

    /// The cIRC screen, on screen or parked.
    ///
    /// Background events have to reach the room even while the reader is
    /// elsewhere, or a parked room would silently stop updating and the unread
    /// badge would count nothing.
    fn circ_mut(&mut self) -> Option<&mut CircScreen> {
        // Three places a live room can be, and all three must be reachable or
        // its background events are silently thrown away:
        //   1. on screen;
        //   2. under a pushed screen (a profile opened with `p`, the `Ctrl+E`
        //      editor, search) - the room is still open, just covered;
        //   3. parked behind another tab.
        // (2) was missed when parking was added. It mattered little while the
        // REST poll healed it within 3s, and a great deal once that poll backed
        // off to 45s, because the stream keeps stamping liveness whether or not
        // the event was applied - so the poll stays slow exactly while the
        // events it would replace are being dropped.
        if matches!(&self.screen, Screen::Circ(_)) {
            let Screen::Circ(s) = &mut self.screen else {
                unreachable!("just matched")
            };
            return Some(s);
        }
        if let Some(s) = self
            .back_stack
            .iter_mut()
            .rev()
            .find_map(|screen| match screen {
                Screen::Circ(s) => Some(s),
                _ => None,
            })
        {
            return Some(s);
        }
        self.parked_circ.as_deref_mut()
    }

    /// The same, read-only.
    fn circ_ref(&self) -> Option<&CircScreen> {
        std::iter::once(&self.screen)
            .chain(self.back_stack.iter().rev())
            .find_map(|screen| match screen {
                Screen::Circ(s) => Some(s),
                _ => None,
            })
            .or(self.parked_circ.as_deref())
    }

    /// The cIRC room the user is in right now, if any. The screen owns that
    /// fact, so the presence driver asks it rather than keeping a second copy
    /// that could drift (§ Announce Your Presence).
    ///
    /// The back stack counts: pushing search (or a profile) over an open room
    /// doesn't take the user out of it, and the room's streams keep running, so
    /// quitting from up there still has presence to withdraw.
    fn open_circ_room(&self) -> Option<String> {
        std::iter::once(&self.screen)
            .chain(self.back_stack.iter().rev())
            .find_map(|screen| match screen {
                Screen::Circ(s) => s.open_room_id().map(str::to_string),
                _ => None,
            })
    }

    /// Stamp "the user just did something in the room" and wake the heartbeat,
    /// which is how somebody coming back from idle stops reading as idle
    /// without waiting out a whole beat (§ Announce Your Presence).
    fn note_circ_activity(&self) {
        if !crate::config::get().circ_presence || self.open_circ_room().is_none() {
            return;
        }
        self.circ_activity_ms.store(now_millis(), Ordering::Relaxed);
        self.circ_activity_notify.notify_one();
    }

    /// Withdraw our presence from `room_id` (§ Leave a Room). Optional but
    /// polite: without it we stay in the room's user list until the server's
    /// `staleAfterMs` elapses. A no-op when the broadcast is switched off in
    /// config, since we never announced in the first place.
    fn leave_circ_presence(&mut self, room_id: Option<String>) {
        let Some(room_id) = room_id else {
            return;
        };
        if !crate::config::get().circ_presence {
            return;
        }
        let client = self.client.clone();
        tokio::spawn(async move {
            if let Err(e) = client.leave_circ_room(&room_id).await {
                tracing::debug!(error = %e, room_id, "leave_circ_room failed");
            }
        });
    }

    /// Take down the typing flag we are publishing, whichever conversation it
    /// is on (§ Typing Indicator).
    fn leave_cmail_conversation(&mut self) {
        if let Some(conversation_id) = self.typing.take_published() {
            self.spawn_clear_cmail_typing(conversation_id);
        }
    }

    /// Take down the typing flag only if it is the one `conversation_id` names,
    /// so a stale "the composer went idle" report can't cancel a flag we have
    /// since raised on another thread.
    fn clear_cmail_typing_for(&mut self, conversation_id: &str) {
        if self.typing.published_on(conversation_id) {
            self.leave_cmail_conversation();
        }
    }

    /// The screen reports an unsent draft on every keystroke; this is where
    /// that becomes at most one `POST` per the server's `heartbeatMs`
    /// (§ Typing Indicator).
    fn note_cmail_typing(&mut self, conversation_id: String) {
        if !crate::config::get().cmail_typing {
            return;
        }
        self.typing.touch();
        if self.typing.due(&conversation_id, Instant::now()) {
            self.typing.mark_sent(&conversation_id);
            self.spawn_set_cmail_typing(conversation_id);
        }
    }

    /// Keep the published typing flag in step with the composer once per tick:
    /// re-post it on the server's cadence while the draft is being worked on,
    /// and withdraw it once the composer has been quiet for
    /// [`TYPING_IDLE_AFTER`] or has stopped holding a draft at all.
    fn drive_cmail_typing(&mut self) {
        if !crate::config::get().cmail_typing {
            return;
        }
        let now = Instant::now();
        let drafting = match &self.screen {
            Screen::Cmail(s) => s.typing_conversation().map(str::to_string),
            _ => None,
        };
        match drafting {
            Some(conversation_id) if !self.typing.is_idle(now) => {
                if self.typing.due(&conversation_id, now) {
                    self.typing.mark_sent(&conversation_id);
                    self.spawn_set_cmail_typing(conversation_id);
                }
            }
            _ => self.leave_cmail_conversation(),
        }
    }

    /// Withdraw everything this session publishes about the user, bounded by
    /// [`BROADCAST_TEARDOWN_GRACE`] (§ Leave a Room, § Typing Indicator).
    ///
    /// Both are state the server expires on its own, so overrunning the budget
    /// costs at most one staleness window of stale presence on somebody else's
    /// screen. A client that cannot exit is worse.
    async fn broadcast_teardown(&mut self) {
        // Invalidate the generation FIRST, the same ordering goto_root uses.
        // The heartbeat loop is otherwise still live while the withdrawal is in
        // flight, and a beat landing after the DELETE re-announces the user into
        // the room they just left, where they then linger for staleAfterMs.
        self.circ_stream_epoch.fetch_add(1, Ordering::SeqCst);
        self.cmail_stream_epoch.fetch_add(1, Ordering::SeqCst);
        let room = crate::config::get()
            .circ_presence
            .then(|| self.live_circ_room.clone())
            .flatten();
        let conversation = self.typing.take_published();
        if room.is_none() && conversation.is_none() {
            return;
        }
        let client = self.client.clone();
        let withdraw = async move {
            if let Some(room_id) = room {
                if let Err(e) = client.leave_circ_room(&room_id).await {
                    tracing::debug!(error = %e, room_id, "leave_circ_room on exit failed");
                }
            }
            if let Some(conversation_id) = conversation {
                if let Err(e) = client.clear_cmail_typing(&conversation_id).await {
                    tracing::debug!(error = %e, conversation_id, "clear typing on exit failed");
                }
            }
        };
        if tokio::time::timeout(BROADCAST_TEARDOWN_GRACE, withdraw)
            .await
            .is_err()
        {
            tracing::debug!("broadcast teardown timed out; the server will expire it");
        }
    }

    // Edit, report and poke ----------------------------------------------------

    /// The copy of `post_id` the active screen already holds, if any. Used to
    /// carry the fields an edit does not touch (the frozen slug, the publish
    /// time) into the edit flow without spending a fetch.
    fn held_entry(&self, post_id: &str) -> Option<Entry> {
        let find = |items: &[Entry]| items.iter().find(|e| e.post_id == post_id).cloned();
        match &self.screen {
            Screen::Feed(s) => find(&s.list.items),
            Screen::TopicFeed(s) => find(&s.list.items),
            Screen::Profile(s) => find(&s.posts.items),
            Screen::PostDetail(s) => (s.entry.post_id == post_id).then(|| s.entry.clone()),
            _ => None,
        }
    }

    /// The copy of `reply_id` the active screen already holds, if any.
    fn held_reply(&self, reply_id: &str) -> Option<Reply> {
        match &self.screen {
            Screen::PostDetail(s) => s.replies.iter().find(|r| r.reply_id == reply_id).cloned(),
            Screen::Profile(s) => s
                .replies
                .items
                .iter()
                .find(|r| r.reply_id == reply_id)
                .cloned(),
            _ => None,
        }
    }

    /// Fold a freshly re-read entry into whichever screen is showing it. This
    /// is the in-place refresh an edit needs: `PATCH /v1/posts/:id` answers
    /// with an id rather than the updated resource (§ Edit Entry), so without
    /// it the reader keeps looking at the text they just replaced.
    fn apply_refreshed_entry(&mut self, post_id: &str, fresh: Entry) {
        self.shuffle_pool.harvest(std::slice::from_ref(&fresh));
        let mut refetch = false;
        // Every screen holding the entry, not only the top one: an edit made
        // from post detail leaves the feed it was opened from underneath, and
        // that row must not keep the old event, warning or text.
        for screen in std::iter::once(&mut self.screen).chain(self.back_stack.iter_mut()) {
            match screen {
                Screen::PostDetail(s) if s.entry.post_id == post_id => {
                    refetch |= s.replace_entry(fresh.clone());
                }
                Screen::Feed(s) => {
                    s.apply_edited_entry(&fresh);
                }
                Screen::TopicFeed(s) => {
                    s.apply_edited_entry(&fresh);
                }
                Screen::Profile(s) => {
                    s.apply_edited_entry(fresh.clone());
                }
                Screen::Bookmarks(s) => {
                    for held in s.list.items.iter_mut().filter_map(|b| b.post.as_mut()) {
                        if held.post_id == post_id {
                            *held = fresh.clone();
                        }
                    }
                }
                Screen::Guild(s) => {
                    for held in s.threads.iter_mut().map(|t| &mut t.entry) {
                        if held.post_id == post_id {
                            *held = fresh.clone();
                        }
                    }
                }
                _ => {}
            }
        }
        // The fresh copy may show an image the old one did not, a lifted
        // content warning included. A no-op off post detail.
        self.ensure_detail_images_fetched();
        // Or an event it did not have, whose attendance is not yet known.
        if refetch {
            self.spawn_attendance(post_id);
        }
    }

    /// Open the edit flow for an already-published entry (§ Edit Entry): the
    /// body goes to the editor first, exactly like composing, and the compose
    /// confirm screen then diffs every field against the snapshot the kind
    /// carries so only what changed is sent.
    async fn start_entry_edit(&mut self, entry: &Entry) {
        if self.reopen_unsent_compose(&ComposeKind::edit_entry(entry)) {
            return;
        }
        if Self::external_editor_set() {
            match self.run_editor(entry.content.clone()).await {
                Ok(content) if !content.trim().is_empty() => {
                    self.push_screen(Screen::Compose(ComposeScreen::from_entry(entry, content)));
                }
                Ok(_) => self.toast_editor_empty(),
                Err(msg) => self.toast_editor_failed(&msg),
            }
            return;
        }
        let screen = EditorScreen::new(
            EditorPurpose::EditBody {
                kind: ComposeKind::edit_entry(entry),
            },
            &entry.content,
        );
        self.push_screen(Screen::Editor(screen));
    }

    /// Open the edit flow for an already-posted reply (§ Edit Reply), where
    /// content is the only editable field.
    async fn start_reply_edit(&mut self, reply: &Reply) {
        if self.reopen_unsent_compose(&ComposeKind::edit_reply(reply)) {
            return;
        }
        if Self::external_editor_set() {
            match self.run_editor(reply.content.clone()).await {
                Ok(content) if !content.trim().is_empty() => {
                    self.push_screen(Screen::Compose(ComposeScreen::from_reply(reply, content)));
                }
                Ok(_) => self.toast_editor_empty(),
                Err(msg) => self.toast_editor_failed(&msg),
            }
            return;
        }
        let screen = EditorScreen::new(
            EditorPurpose::EditBody {
                kind: ComposeKind::edit_reply(reply),
            },
            &reply.content,
        );
        self.push_screen(Screen::Editor(screen));
    }

    /// Nudge another user (§ Poke a User). The budget is 1/hour and 8/day
    /// *across every user*, so a poke that cannot fire says so with the same
    /// countdown a throttled compose gets, rather than appearing to do nothing
    /// while the client-side limiter waits out the hour.
    fn poke_user(&mut self, username: String) {
        if self.block_write_if_offline() {
            return;
        }
        let secs = self
            .client
            .time_until_writable(EndpointKey::UsersPoke)
            .as_secs();
        if secs > 0 {
            self.toast = Some(if secs <= 90 {
                Toast::countdown("rate limited · poke in", secs)
            } else {
                Toast::warning("poke limit reached · one an hour, eight a day")
            });
            return;
        }
        if let Screen::Profile(s) = &mut self.screen {
            s.poke_pending = true;
        }
        self.spawn_poke(username);
    }

    /// React to a connectivity/auth signal distilled from a background error
    /// (see [`ApiSignal`]). This is the single funnel the three reliability
    /// behaviors hang off of.
    fn handle_api_signal(&mut self, signal: ApiSignal) {
        match signal {
            ApiSignal::Offline => {
                // Only nudge the poller on the online→offline *transition*. The
                // poller emits Offline itself on each failed retry, so notifying
                // on every signal would defeat its 5s backoff and busy-loop a
                // down connection. The first transition (often from another
                // task's request) wakes it to start fast-checking; from there it
                // self-paces until a poll succeeds and clears the marker.
                if !self.offline {
                    self.offline = true;
                    self.offline_notify.notify_one();
                    self.cmail_notify.notify_one();
                }
            }
            ApiSignal::Online => {
                self.offline = false;
                // A call that got through is what a verified address looks like
                // from here, so stop advertising the resend chord.
                self.email_unverified = false;
            }
            ApiSignal::EmailNotVerified => {
                // The server answered, so we're online, and the session is
                // valid: this must not log anyone out (§ Access). Say plainly
                // what is wrong and how to fix it.
                self.offline = false;
                self.email_unverified = true;
                self.toast = Some(Toast::warning(
                    "email not verified · ctrl+g resends the verification link",
                ));
            }
            ApiSignal::RateLimited { retry_after_secs } => {
                // Getting a rate-limit *response* proves we're online.
                self.offline = false;
                self.toast = Some(Toast::rate_limited(retry_after_secs));
            }
            ApiSignal::SessionExpired => {
                // Ignore once we're already on login (we've logged out), so a
                // burst of in-flight 401s doesn't loop.
                if !self.screen.is_login() {
                    self.pending_logout =
                        Some("Session expired — please sign in again.".to_string());
                }
            }
            ApiSignal::AccountRefused(status) => {
                self.offline = false;
                // Same guard as above. The reason replaces any generic one a
                // racing 401 queued, since it is the more useful of the two.
                if !self.screen.is_login() {
                    self.pending_logout = Some(sentence(status.user_message()));
                }
            }
        }
    }

    /// Expire the active toast once its countdown elapses. Driven by the 1s
    /// ticker while a toast is shown.
    fn tick_toast(&mut self) {
        if self.toast.as_ref().is_some_and(Toast::is_expired) {
            self.toast = None;
        }
    }

    /// Show a brief warning toast for a failed action — but don't clobber a more
    /// specific toast the preceding `ApiSignal` already raised (e.g. the
    /// rate-limit countdown), which is queued just ahead of the failure event.
    fn warn_toast_unless_signalled(&mut self, msg: &str) {
        if self.toast.is_none() {
            self.toast = Some(Toast::warning(msg.to_string()));
        }
    }

    /// Short-circuit an optimistic write while we know we're offline: give the
    /// user instant feedback instead of an optimistic flicker that rolls back a
    /// few seconds later (or a hang until the request times out). Returns true
    /// when the caller should skip the action.
    /// Report cIRC sends the offline gate refused as failed sends.
    ///
    /// The room has already moved each one out of the composer and into its
    /// pending list by the time the gate runs, so stopping there left a
    /// "sending…" row that no result would ever settle and that Ctrl+R (which
    /// retries failed rows only) could not reach: the text was lost. Going
    /// through the ordinary failure path marks each row failed, so it stays on
    /// screen and Ctrl+R sends it once the connection is back.
    fn refuse_circ_sends(&mut self, room_id: &str, contents: impl IntoIterator<Item = String>) {
        for content in contents {
            self.handle_bg_event(BgEvent::CircSent {
                room_id: room_id.to_string(),
                content,
                reply: None,
                result: Err("offline".to_string()),
            });
        }
    }

    /// [`Self::refuse_circ_sends`] for a C-Mail conversation.
    fn refuse_cmail_sends(
        &mut self,
        conversation_id: &str,
        contents: impl IntoIterator<Item = String>,
    ) {
        for content in contents {
            self.handle_bg_event(BgEvent::CmailSent {
                conversation_id: conversation_id.to_string(),
                content,
                result: Err("offline".to_string()),
            });
        }
    }

    fn block_write_if_offline(&mut self) -> bool {
        if self.offline {
            self.toast = Some(Toast::warning(
                "you're offline — try again when reconnected",
            ));
            true
        } else {
            false
        }
    }

    /// Refuse a one-key write the client-side limiter would hold, saying when
    /// it can go, rather than letting `acquire` wait silently (up to a day on a
    /// daily budget) while the reader presses the key again and queues more.
    /// Answers whether it refused.
    fn refuse_if_rate_limited(&mut self, key: EndpointKey, verb: &str) -> bool {
        let secs = self.client.time_until_writable(key).as_secs();
        if secs == 0 {
            return false;
        }
        self.toast = Some(if secs <= 90 {
            Toast::countdown(format!("rate limited — {verb} in"), secs)
        } else {
            Toast::warning(format!("rate limit reached — try {verb} again later"))
        });
        true
    }

    /// When a compose submit would wait on the client-side write limiter, say
    /// so. A short wait shows a countdown and the post goes out at the end of
    /// it. A long one is refused, and the form keeps the text: it used to be
    /// queued as well, so a post the reader was told to try again later, and
    /// had given up on, went out by itself. Answers whether it refused.
    fn refuse_throttled_compose(&mut self) -> bool {
        let (key, verb) = match &self.screen {
            Screen::Compose(s) => match &s.kind {
                ComposeKind::NewEntry => (EndpointKey::EntriesCreate, "posting"),
                ComposeKind::Reply { .. } => (EndpointKey::RepliesCreate, "replying"),
                ComposeKind::NewNote => (EndpointKey::NotesCreate, "saving"),
                ComposeKind::UpdateNote { .. } => (EndpointKey::NotesUpdate, "saving"),
                ComposeKind::GuildThread { .. } => (EndpointKey::GuildsThreadsCreate, "posting"),
                ComposeKind::EditEntry { .. } => (EndpointKey::EntriesEdit, "saving"),
                ComposeKind::EditReply { .. } => (EndpointKey::RepliesEdit, "saving"),
            },
            _ => return false,
        };
        let secs = self.client.time_until_writable(key).as_secs();
        if secs > 90 {
            self.screen.finish_form(Err(format!(
                "rate limit reached, nothing was sent. try {verb} again later"
            )));
            return true;
        }
        if secs > 0 {
            self.toast = Some(Toast::countdown(format!("rate limited — {verb} in"), secs));
        }
        false
    }

    /// If a background call proved the session is dead, log out and surface the
    /// reason on the login screen. Runs in the async loop because `logout`
    /// awaits; the sync bg handler only sets `pending_logout`.
    ///
    /// The reader did not ask for this, so what they were writing is kept and
    /// handed back when the same account signs in again.
    async fn apply_pending_logout(&mut self) {
        let Some(reason) = self.pending_logout.take() else {
            return;
        };
        let mut open = std::mem::take(&mut self.back_stack);
        open.push(std::mem::replace(
            &mut self.screen,
            Screen::Login(LoginScreen::new(String::new())),
        ));
        // cIRC is torn down by `logout`, which looks for it in the stack.
        let (mut open, rest): (Vec<_>, Vec<_>) = open
            .into_iter()
            .partition(|s| matches!(s, Screen::Editor(_)) || s.form().is_some());
        self.back_stack = rest;
        let mut unsent = std::mem::take(&mut self.unsent);
        for form in open.iter_mut().chain(&mut unsent) {
            if form.form().is_some_and(|(_, sending)| sending) {
                form.finish_form(Err(
                    "you were signed out before the server answered. check whether it was sent"
                        .to_string(),
                ));
            }
        }
        self.logout().await;
        let kept = !open.is_empty();
        if kept || !unsent.is_empty() {
            self.drafts = Some(Drafts {
                email: self.last_email.clone(),
                open,
                unsent,
            });
        }
        if let Screen::Login(s) = &mut self.screen {
            s.error = Some(if kept {
                format!("{reason} Your draft is kept.")
            } else {
                reason
            });
        }
    }

    /// The palettes the cycle steps through: the built-ins, plus the user's
    /// `Custom` when `config.toml` defines one.
    fn available_theme_kinds(&self) -> Vec<ThemeKind> {
        let mut kinds = ThemeKind::ALL.to_vec();
        if self.custom_theme.is_some() {
            kinds.push(ThemeKind::Custom);
        }
        kinds
    }

    /// Apply the `colorNicknames` setting to the open room, wherever it is
    /// (see [`Self::circ_mut`]). On means the website's hue per name, fitted to
    /// this terminal's colour mode; off keeps cs-tui's own palette.
    fn apply_nick_colors(&mut self, on: bool) {
        let nick_colors = if on {
            NickColors::Website(self.color_mode)
        } else {
            NickColors::Palette
        };
        if let Some(s) = self.circ_mut() {
            s.set_nick_colors(nick_colors);
        }
    }

    /// Resolve a kind to its concrete palette (`Custom` comes from `config.toml`),
    /// adapted to the terminal's color capability.
    fn resolve_theme(&self, kind: ThemeKind) -> Theme {
        build_theme(kind, self.custom_theme.as_ref(), self.color_mode)
    }

    /// Advance to the next theme palette, apply it live, and persist the choice
    /// to local prefs so it survives restarts. A failed save is non-fatal.
    fn cycle_theme(&mut self) {
        let kinds = self.available_theme_kinds();
        let idx = kinds
            .iter()
            .position(|k| *k == self.theme_kind)
            .unwrap_or(0);
        self.theme_kind = kinds[(idx + 1) % kinds.len()];
        self.theme = self.resolve_theme(self.theme_kind);
        let name = self.theme_kind.name().to_string();
        crate::prefs::Prefs::edit(|p| p.theme = Some(name));
    }

    fn goto_root(&mut self, target: RootKind) {
        if self.screen.form().is_some() {
            self.pop_screen();
        }
        // An open cIRC room is *parked*, not left: its streams, heartbeat and
        // unread count keep running while the reader is on another tab, and it
        // resumes as it was on return. Presence keeps being published, but
        // `note_circ_activity` stops recording activity the moment cIRC is no
        // longer the visible screen, so the server marks the reader idle rather
        // than active. The spec's state for "present but not looking" is idle,
        // not absent (§ Announce Your Presence).
        // The room may be on screen, or under a pushed screen: `p` on a message
        // opens a profile and `Ctrl+E` opens the editor, both of which push the
        // CircScreen onto the back stack, and `back_stack.clear()` below is
        // about to drop it. Without this the room's five tasks keep running and
        // its presence keeps being published for a room with no screen anywhere.
        let circ_in_stack = self
            .back_stack
            .iter()
            .rposition(|s| matches!(s, Screen::Circ(_)));
        if let Some(idx) = circ_in_stack {
            if !matches!(&self.screen, Screen::Circ(_)) {
                let taken = self.back_stack.remove(idx);
                let has_room = matches!(&taken, Screen::Circ(s) if s.open_room_id().is_some());
                match (target != RootKind::Circ && has_room, taken) {
                    (true, Screen::Circ(s)) => self.parked_circ = Some(Box::new(s)),
                    _ => {
                        let leaving = self.live_circ_room.take();
                        self.leave_circ_presence(leaving);
                        self.drop_parked_circ();
                    }
                }
            }
        }
        if matches!(&self.screen, Screen::Circ(_)) {
            let in_room = matches!(&self.screen, Screen::Circ(s) if s.open_room_id().is_some());
            if target != RootKind::Circ && in_room {
                // A placeholder for the instant between taking the room out and
                // the `match target` below assigning the real screen.
                let taken = std::mem::replace(&mut self.screen, Screen::Circ(CircScreen::new()));
                if let Screen::Circ(s) = taken {
                    self.parked_circ = Some(Box::new(s));
                }
            } else {
                // Either leaving cIRC from the room list, where there is
                // nothing worth keeping alive, or pressing the cIRC key while
                // already in a room. The second is the escape hatch back to the
                // room list, and it is a real leave: the room is about to be
                // replaced by a fresh list with no way back to it, so its
                // streams, heartbeat and presence must stop with it. Parking
                // without this leaked all three for a room the reader could no
                // longer see.
                let leaving = self.live_circ_room.take();
                self.leave_circ_presence(leaving);
                self.drop_parked_circ();
            }
        }
        self.leave_cmail_conversation();
        // The cIRC epoch is deliberately NOT bumped here any more: its tasks
        // are keyed on their generation, and bumping would stop the very
        // streams a parked room needs. C-Mail still tears down, since its
        // conversation really is closed.
        self.cmail_stream_epoch.fetch_add(1, Ordering::SeqCst);
        self.next_nav();
        for left in std::mem::take(&mut self.back_stack) {
            self.keep_if_sending(left);
        }
        self.current_root = Some(target);
        match target {
            RootKind::Feed => {
                self.screen = Screen::Feed(FeedScreen::new());
                self.spawn_feed_initial();
            }
            RootKind::Notifications => {
                let mut s = NotificationsScreen::new();
                s.filter = NotificationsFilter::All;
                // Seed it with the badge's own figure so the status line is
                // right from the first frame, not from the next poll.
                s.set_unread_count(self.unread_count);
                self.screen = Screen::Notifications(s);
                self.spawn_notifications_initial(NotificationsFilter::All, Vec::new());
            }
            RootKind::Cmail => {
                self.screen = Screen::Cmail(CmailScreen::new());
                self.spawn_cmail_conversations();
            }
            // Reaching cIRC any other way than the deep link itself clears the
            // remembered origin, or a later `Esc` from an unrelated room would
            // teleport the reader to whatever tab a long-forgotten notification
            // came from.
            RootKind::Circ if self.pending_circ_room.is_none() => {
                self.circ_return_to = None;
                match self.parked_circ.take() {
                    Some(parked) => {
                        self.screen = Screen::Circ(*parked);
                        let seen = self.circ_unread > 0;
                        self.circ_unread = 0;
                        self.ensure_circ_images_fetched();
                        // Clearing the badge locally is only half of it: the
                        // server still holds the room unread, so the website and
                        // any other client keep showing it. Only when there was
                        // something to clear, to stay well inside the 60/min
                        // mark-read budget on rapid tab flipping.
                        if seen {
                            if let Some(room_id) = self.live_circ_room.clone() {
                                self.spawn_circ_mark_read(room_id);
                            }
                        }
                    }
                    None => {
                        self.screen = Screen::Circ(CircScreen::new());
                        self.spawn_circ_rooms();
                    }
                }
            }
            RootKind::Circ => match self.parked_circ.take() {
                // Resume the room exactly as it was: history, draft, images and
                // all. Its streams never stopped, so nothing needs respawning.
                Some(parked) => {
                    self.screen = Screen::Circ(*parked);
                    self.circ_unread = 0;
                    // Image fetching is gated on cIRC being the visible screen,
                    // so pictures that arrived while parked were never asked
                    // for. Without this they stay blank gaps until the next
                    // message happens to trigger the driver.
                    self.ensure_circ_images_fetched();
                }
                None => {
                    self.screen = Screen::Circ(CircScreen::new());
                    self.spawn_circ_rooms();
                }
            },
            RootKind::Bookmarks => {
                self.screen = Screen::Bookmarks(BookmarksScreen::new());
                self.spawn_bookmarks_initial();
            }
            RootKind::Topics => {
                // Pure view over the background-warmed cache (it keeps filling
                // while open via `TopicsPrefetched`); the screen never fetches.
                let mut s = TopicsScreen::new();
                s.set_topics(self.topics_cache.clone(), self.topics_complete);
                s.set_topic_prefs(self.topic_follows.clone(), self.topic_mutes.clone());
                self.screen = Screen::Topics(s);
                // Lazily fetch follow/mute prefs the first time topics is opened.
                self.load_topic_prefs();
            }
            RootKind::Profile => {
                self.screen = Screen::Profile(ProfileScreen::new_own());
                self.spawn_profile_user_me();
            }
            RootKind::Journal => {
                self.screen = Screen::Journal(JournalScreen::new());
                self.spawn_notes_initial();
            }
            RootKind::Settings => {
                self.screen = Screen::Settings(SettingsScreen::new());
                self.spawn_settings_load();
            }
            RootKind::Guilds => {
                self.screen = Screen::Guilds(GuildsScreen::new());
                self.spawn_guilds_initial();
            }
            RootKind::Programs => {
                let s = ProgramsScreen::new();
                let query = s.query();
                self.screen = Screen::Programs(s);
                self.spawn_programs(query, None);
            }
        }
    }

    // Spawn helpers -----------------------------------------------------------

    fn spawn_login(&self, email: String, password: String) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .login(&email, &password)
                .await
                .map(|_| email)
                .map_err(|e| login_error_text(&e).unwrap_or_else(|| note_api_err(&tx, e)));
            let _ = tx.send(BgEvent::LoginResult(result));
        });
    }

    fn spawn_feed_initial(&self) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .list_entries(None, None)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::FeedInitial(result));
        });
    }

    fn spawn_feed_more(&self, cursor: Option<String>) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .list_entries(cursor.as_deref(), None)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::FeedMore {
                after: cursor,
                result,
            });
        });
    }

    /// The active read filter + type-bucket from the notifications screen
    /// (defaults when it isn't the current screen).
    fn notification_query(&mut self) -> (NotificationsFilter, Vec<NotificationType>) {
        held!(self, Notifications).map_or((NotificationsFilter::All, Vec::new()), |s| {
            (s.filter, s.selected_types())
        })
    }

    fn spawn_notifications_initial(
        &self,
        filter: NotificationsFilter,
        types: Vec<NotificationType>,
    ) {
        // Every fresh query funnels through here, so this is the one place the
        // generation has to advance. Any page still in flight for the previous
        // filter is now stale and will be dropped on arrival.
        let epoch = self.notifications_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .list_notifications(None, None, filter, &types)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::NotificationsInitial(epoch, result));
        });
    }

    fn spawn_notifications_more(
        &self,
        filter: NotificationsFilter,
        types: Vec<NotificationType>,
        cursor: Option<String>,
    ) {
        // Continues the CURRENT query, so it rides the existing generation
        // rather than starting a new one.
        let epoch = self.notifications_epoch.load(Ordering::SeqCst);
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .list_notifications(cursor.as_deref(), None, filter, &types)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::NotificationsMore(epoch, result));
        });
    }

    /// Fetch the follow-up notifications page the screen asked for, if it did.
    ///
    /// v0.8.6 drops muted, blocked and switched-off types out of a page after
    /// taking it (§ List Notifications), so a page can land empty with plenty
    /// behind it, and an empty list has no last row for the reader to scroll
    /// off. The screen hands back the cursor of a page like that and marks
    /// itself loading; dropping it would strand the screen on "loading…" and
    /// truncate the reader's notifications at the first muted one. Reports
    /// whether a page was actually requested.
    fn chase_notifications_page(&mut self, next: Option<String>) -> bool {
        let Some(cursor) = next else {
            return false;
        };
        let (filter, types) = self.notification_query();
        self.spawn_notifications_more(filter, types, Some(cursor));
        true
    }

    fn spawn_mark_notification_read(&self, notification_id: String) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            match client.mark_notification_read(&notification_id).await {
                Ok(()) => {
                    let _ = tx.send(BgEvent::NotificationMarkedRead);
                }
                Err(e) => {
                    let msg = note_api_err(&tx, e);
                    tracing::warn!(error = %msg, notification_id, "mark_notification_read failed");
                    let _ = tx.send(BgEvent::NotificationMarkFailed { notification_id });
                }
            }
        });
    }

    fn spawn_mark_all_notifications_read(&self) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            match client.mark_all_notifications_read().await {
                Ok(_) => {
                    let _ = tx.send(BgEvent::AllNotificationsMarked);
                }
                Err(e) => {
                    let msg = note_api_err(&tx, e);
                    tracing::warn!(error = %msg, "mark_all_notifications_read failed");
                    let _ = tx.send(BgEvent::AllNotificationsMarkFailed);
                }
            }
        });
    }

    fn spawn_cmail_conversations(&self) {
        // Returning to the conversation list is the single point every "left the
        // open conversation" path funnels through (back, list refresh, opening
        // the section), so bumping the stream generation here tears down any live
        // message stream without threading a stop call through each caller.
        self.cmail_stream_epoch.fetch_add(1, Ordering::SeqCst);
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .list_cmail_conversations()
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::CmailConversations(result));
        });
    }

    fn spawn_cmail_messages(&self, conversation_id: String, before: Option<i64>) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        // `before == None` is a fresh load / refresh / post-send reload; anything
        // else is a scroll-back page.
        let initial = before.is_none();
        tokio::spawn(async move {
            let result = client
                .read_cmail_conversation(&conversation_id, before, None)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::CmailMessages {
                conversation_id,
                initial,
                result,
            });
        });
    }

    /// Open the live RTDB stream for `conversation_id` so incoming messages
    /// appear without a manual refresh (API v0.8.4 § Reading in real time). Bumps
    /// the stream generation to supersede any prior conversation's stream; the
    /// task self-terminates once its generation is no longer current.
    /// Watch the open conversation: the live SSE stream *and* a periodic REST
    /// re-read, so a DM thread always refreshes even if the SSE subscription
    /// never fires (both share `cmail_stream_epoch`, so leaving stops them).
    fn spawn_cmail_stream(&self, conversation_id: String) {
        let epoch = self.cmail_stream_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let epoch_ref = self.cmail_stream_epoch.clone();
        // A fresh conversation distrusts its stream until it proves itself.
        self.cmail_stream_live_ms.store(0, Ordering::Relaxed);
        tokio::spawn(cmail_stream_loop(
            self.client.clone(),
            self.bg_tx.clone(),
            conversation_id.clone(),
            epoch,
            epoch_ref.clone(),
            self.cmail_stream_live_ms.clone(),
        ));
        tokio::spawn(cmail_conversation_poll_loop(
            self.client.clone(),
            self.bg_tx.clone(),
            conversation_id.clone(),
            epoch,
            epoch_ref.clone(),
            self.cmail_stream_live_ms.clone(),
        ));
        // The other participant's typing flag: the live node, plus one read so
        // an indicator that is already up shows before the first event.
        tokio::spawn(cmail_presence_stream_loop(
            self.client.clone(),
            self.bg_tx.clone(),
            conversation_id.clone(),
            epoch,
            epoch_ref,
        ));
        self.spawn_read_cmail_typing(conversation_id, epoch);
    }

    fn spawn_circ_rooms(&self) {
        // Returning to the room list tears down any live room stream (same
        // chokepoint pattern as C-Mail conversations).
        self.circ_stream_epoch.fetch_add(1, Ordering::SeqCst);
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .list_circ_rooms()
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::CircRooms(result));
        });
    }

    fn spawn_circ_messages(&self, room_id: String, before: Option<i64>) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        let initial = before.is_none();
        tokio::spawn(async move {
            let result = client
                .read_circ_room(&room_id, before, None)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::CircMessages {
                room_id,
                initial,
                result,
            });
        });
    }

    fn spawn_circ_send(&self, room_id: String, content: String) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let (reply, result) = match client.send_circ_message(&room_id, &content).await {
                Ok(resp) => (resp.reply, Ok(())),
                Err(e) => (None, Err(note_api_err(&tx, e))),
            };
            let _ = tx.send(BgEvent::CircSent {
                room_id,
                content,
                reply,
                result,
            });
        });
    }

    fn spawn_circ_mark_read(&self, room_id: String) {
        let client = self.client.clone();
        tokio::spawn(async move {
            if let Err(e) = client.mark_circ_read(&room_id).await {
                tracing::debug!(error = %e, room_id, "mark_circ_read failed");
            }
        });
    }

    /// Start watching the open room: the live SSE stream (instant when Firebase
    /// delivers) *and* a periodic REST re-read, so an open channel always
    /// refreshes even if the SSE subscription never fires. Both share the stream
    /// generation, so leaving/switching rooms stops them.
    fn spawn_circ_room_watch(&self, room_id: String) {
        let epoch = self.circ_stream_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let epoch_ref = self.circ_stream_epoch.clone();
        // A fresh room starts distrusting the stream, so the poll runs fast
        // until this room's stream has actually said something.
        self.circ_stream_live_ms.store(0, Ordering::Relaxed);
        // Live SSE.
        tokio::spawn(circ_stream_loop(
            self.client.clone(),
            self.bg_tx.clone(),
            room_id.clone(),
            epoch,
            epoch_ref.clone(),
            self.circ_stream_live_ms.clone(),
        ));
        // REST fallback, paced against whether the stream is actually working.
        tokio::spawn(circ_room_poll_loop(
            self.client.clone(),
            self.bg_tx.clone(),
            room_id.clone(),
            epoch,
            epoch_ref.clone(),
            self.circ_stream_live_ms.clone(),
        ));
        // Who's in the room: one REST snapshot now, then the live node
        // (§ Who's in a room, § Reading a room in real time), plus a slow REST
        // re-read so the roster survives the stream dying or never starting.
        self.spawn_circ_room_users(room_id.clone());
        tokio::spawn(circ_presence_stream_loop(
            self.client.clone(),
            self.bg_tx.clone(),
            room_id.clone(),
            epoch,
            epoch_ref.clone(),
        ));
        tokio::spawn(circ_room_users_poll_loop(
            self.client.clone(),
            self.bg_tx.clone(),
            room_id.clone(),
            epoch,
            epoch_ref.clone(),
        ));
        // Our own presence, if the user lets us publish it.
        if crate::config::get().circ_presence {
            tokio::spawn(circ_presence_beat_loop(
                self.client.clone(),
                self.bg_tx.clone(),
                room_id,
                epoch,
                epoch_ref,
                self.circ_activity_ms.clone(),
                self.circ_activity_notify.clone(),
            ));
        }
    }

    /// Re-read the open room's user list (§ Who's in a room). Tagged with the
    /// stream generation so a snapshot for a room the user has already left is
    /// dropped instead of landing on the new one.
    fn spawn_circ_room_users(&self, room_id: String) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        let epoch = self.circ_stream_epoch.load(Ordering::SeqCst);
        tokio::spawn(async move {
            let result = client
                .list_circ_room_users(&room_id)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::CircRoomUsers {
                room_id,
                epoch,
                result,
            });
        });
    }

    /// Read the handles muted in `room_id` out of Settings (§ Commands,
    /// "Muting"). The wire shape of `mutedUsersByRoom` is not documented, so
    /// this goes through cs-api's lenient accessor rather than assuming one; a
    /// failure simply leaves the view unfiltered, which is the safe way to be
    /// wrong about a display filter.
    fn spawn_circ_muted_users(&self, room_id: String) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            match client.get_settings().await {
                Ok(settings) => {
                    let usernames = settings
                        .muted_users_in_room(&room_id)
                        .into_iter()
                        .map(str::to_string)
                        .collect();
                    let _ = tx.send(BgEvent::CircMutedUsers { room_id, usernames });
                    // § Settings: "colorNicknames (default off)".
                    let _ = tx.send(BgEvent::CircNickColors(
                        settings.color_nicknames.unwrap_or(false),
                    ));
                }
                Err(e) => {
                    let msg = note_api_err(&tx, e);
                    tracing::debug!(error = %msg, room_id, "circ mute list load failed");
                }
            }
        });
    }

    /// Tombstone one of the user's own messages (§ Delete Your Message). The
    /// delete is soft and cannot be undone, and each of its three refusals says
    /// something different, so they are translated here rather than shown as
    /// one generic failure.
    fn spawn_circ_delete_message(&self, room_id: String, message_id: String) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let mut already_deleted = false;
            let result = match client.delete_circ_message(&room_id, &message_id).await {
                Ok(_) => Ok(()),
                Err(e) => {
                    already_deleted = matches!(
                        e,
                        ApiError::Api {
                            code: ErrorCode::Conflict,
                            ..
                        }
                    );
                    let specific = circ_delete_message_error(&e);
                    let fallback = note_api_err(&tx, e);
                    Err(specific.unwrap_or(fallback))
                }
            };
            let _ = tx.send(BgEvent::CircMessageDeleted {
                room_id,
                message_id,
                result,
                already_deleted,
            });
        });
    }

    /// Delete one of the reader's own C-Mail messages (v0.9.8 § Delete a
    /// Message), whose `403`/`404`/`409` read the same as cIRC's.
    fn spawn_cmail_delete_message(&self, conversation_id: String, message_id: String) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let mut already_deleted = false;
            let result = match client
                .delete_cmail_message(&conversation_id, &message_id)
                .await
            {
                Ok(_) => Ok(()),
                Err(e) => {
                    already_deleted = matches!(
                        e,
                        ApiError::Api {
                            code: ErrorCode::Conflict,
                            ..
                        }
                    );
                    let specific = circ_delete_message_error(&e);
                    let fallback = note_api_err(&tx, e);
                    Err(specific.unwrap_or(fallback))
                }
            };
            let _ = tx.send(BgEvent::CmailMessageDeleted {
                conversation_id,
                message_id,
                result,
                already_deleted,
            });
        });
    }

    /// Report someone else's message (§ Flag a Message).
    fn spawn_circ_flag_message(&self, room_id: String, message_id: String, reason: Option<String>) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .flag_circ_message(&room_id, &message_id, reason.as_deref())
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::Flagged(result));
        });
    }

    /// Hide a handle in this room. There is no mute endpoint: § Commands makes
    /// the mute family slash commands that post nothing and answer with a reply
    /// line, and the list they change lives in Settings.
    fn spawn_circ_mute_user(&self, room_id: String, username: String) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let command = format!("/mute {username}");
            let result = client
                .send_circ_message(&room_id, &command)
                .await
                .map(|response| response.reply.unwrap_or(format!("muted @{username}")))
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::CircMuted { room_id, result });
        });
    }

    /// Publish the typing flag for `conversation_id` (§ Typing Indicator). The
    /// response names the cadence to refresh at, which is why it comes back to
    /// the shell rather than being discarded.
    fn spawn_set_cmail_typing(&self, conversation_id: String) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .set_cmail_typing(&conversation_id)
                .await
                .map(Box::new)
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::CmailTypingSet {
                conversation_id,
                result,
            });
        });
    }

    /// Withdraw the typing flag (§ Typing Indicator). Fire-and-forget: the flag
    /// ages out on its own, so a failure here costs one staleness window on the
    /// other person's screen and nothing else.
    fn spawn_clear_cmail_typing(&self, conversation_id: String) {
        let client = self.client.clone();
        tokio::spawn(async move {
            if let Err(e) = client.clear_cmail_typing(&conversation_id).await {
                tracing::debug!(error = %e, conversation_id, "clear_cmail_typing failed");
            }
        });
    }

    /// Read who is typing right now, once, on opening a thread, so an indicator
    /// that was already up shows before the live node's first event.
    fn spawn_read_cmail_typing(&self, conversation_id: String, epoch: u64) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            match client.read_cmail_typing(&conversation_id).await {
                Ok(status) => {
                    let _ = tx.send(BgEvent::CmailTypingRead {
                        conversation_id,
                        epoch,
                        status: Box::new(status),
                    });
                }
                Err(e) => {
                    tracing::debug!(error = %e, conversation_id, "read_cmail_typing failed");
                }
            }
        });
    }

    /// Report an entry (§ Flag an Entry). Reporting is idempotent and shares
    /// one budget with the reply and message endpoints, so all three land on
    /// the same event.
    fn spawn_flag_entry(&self, post_id: String, reason: Option<String>) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .flag_entry(&post_id, reason.as_deref())
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::Flagged(result));
        });
    }

    /// Report a reply (§ Flag a Reply).
    fn spawn_flag_reply(&self, reply_id: String, reason: Option<String>) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .flag_reply(&reply_id, reason.as_deref())
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::Flagged(result));
        });
    }

    /// Nudge another user (§ Poke a User).
    fn spawn_poke(&self, username: String) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .poke_user(&username)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::Poked(result));
        });
    }

    /// Ask for a fresh verification mail (§ Resend Verification Email), the
    /// documented cure for the `403 EMAIL_NOT_VERIFIED` § Access describes.
    fn spawn_resend_verification(&self) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .resend_verification()
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::VerificationResent(result));
        });
    }

    /// Re-read one entry after an edit, since `PATCH /v1/posts/:id` answers
    /// with the post id rather than the updated resource (§ Edit Entry). Same
    /// shape as the profile update path, which also re-fetches.
    fn spawn_entry_refresh(&self, post_id: String) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .get_entry(&post_id)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::EntryRefreshed { post_id, result });
        });
    }

    /// Read the signed-in account's id out of the id token. It costs no
    /// request, and the cIRC screen needs it to tell the user's own messages
    /// from everyone else's.
    fn spawn_viewer_identity(&self) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let tokens = client.tokens().await;
            match cs_api::rtdb::uid_from_jwt(&tokens.id_token) {
                Ok(uid) => {
                    let _ = tx.send(BgEvent::ViewerIdentity(uid));
                }
                Err(e) => {
                    tracing::debug!(error = %e, "can't read the account id from the id token");
                }
            }
        });
    }

    fn spawn_search(&self, query: String) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .search_all(&query)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::SearchResults(result));
        });
    }

    /// Read each search post hit's entry for its content warning, one at a
    /// time (see [`super::search`]). At most eight, and only ever right after a
    /// search the reader ran. A failure leaves that hit's text hidden rather
    /// than guessing it is clear.
    fn spawn_search_post_checks(&self, post_ids: Vec<String>) {
        if post_ids.is_empty() {
            return;
        }
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            for post_id in post_ids {
                let check = match client.get_entry(&post_id).await {
                    Ok(entry) => match entry.cw() {
                        Some(cw) => super::search::PostCheck::Warned(cw.to_string()),
                        None => super::search::PostCheck::Clear,
                    },
                    Err(e) => {
                        let msg = note_api_err(&tx, e);
                        tracing::debug!(error = %msg, post_id, "search hit check failed");
                        super::search::PostCheck::Unavailable
                    }
                };
                if tx
                    .send(BgEvent::SearchPostChecked { post_id, check })
                    .is_err()
                {
                    return;
                }
            }
        });
    }

    /// `GET /v1/programs` (§ Browse the Gallery). `before` is the previous
    /// page's cursor; `None` reloads from the top.
    fn spawn_programs(&self, query: cs_api::ProgramQuery, before: Option<String>) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        let more = before.is_some();
        // A fresh query advances the generation; a follow-up page rides the one
        // its list already belongs to, so it is dropped if the query moved on
        // under it.
        let epoch = if more {
            self.programs_epoch.load(Ordering::SeqCst)
        } else {
            self.programs_epoch.fetch_add(1, Ordering::SeqCst) + 1
        };
        tokio::spawn(async move {
            let result = client
                .list_programs(&query, before.as_deref(), None)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::ProgramsListed {
                epoch,
                more,
                result,
            });
        });
    }

    fn spawn_program_source(&self, program_id: String, release: Option<u32>) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .get_program_source(&program_id, release)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::ProgramSourceLoaded { program_id, result });
        });
    }

    /// Read the file, then publish it (§ Publish).
    ///
    /// The read is here rather than on the UI thread because the ceilings run to
    /// megabytes, and it is the step most likely to fail — a mistyped path — so
    /// its error has to read as a file problem rather than as an API one.
    fn spawn_program_publish(
        &self,
        name: String,
        description: String,
        runtime: cs_api::Runtime,
        note: Option<String>,
        source_path: String,
    ) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let source = match tokio::fs::read(&source_path).await {
                Ok(bytes) => bytes,
                Err(e) => {
                    let _ = tx.send(BgEvent::ProgramPublished(Err(format!(
                        "could not read {source_path}: {e}"
                    ))));
                    return;
                }
            };
            let mut program = cs_api::NewProgram::new(name, description, source, runtime);
            if let Some(note) = note {
                program = program.with_note(note);
            }
            let result = client
                .publish_program(&program)
                .await
                .map_err(|e| note_api_err(&tx, e))
                .map(|published| {
                    // The three outcomes read differently and only a caller
                    // that saw the response can tell them apart.
                    let release = published.release;
                    if published.is_new_release() {
                        format!("published {} v{release}", published.name)
                    } else if published.restored {
                        format!("{} is back in the gallery at v{release}", published.name)
                    } else {
                        format!(
                            "{} is already at v{release} — nothing to publish",
                            published.name
                        )
                    }
                });
            let _ = tx.send(BgEvent::ProgramPublished(result));
        });
    }

    fn spawn_program_recall(&self, program_id: String, purge: bool) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let call = if purge {
                client.purge_program(&program_id).await
            } else {
                client.recall_program(&program_id).await
            };
            let result = call.map_err(|e| note_api_err(&tx, e)).map(|recalled| {
                let name = recalled.name;
                if recalled.deleted {
                    format!("deleted {name}")
                } else {
                    format!("{name} is out of the gallery")
                }
            });
            let _ = tx.send(BgEvent::ProgramRecalled(result));
        });
    }

    /// Write a fetched program source to a local file.
    ///
    /// Refuses to overwrite: this writes a file the user named by hand into a
    /// directory the client knows nothing about, and clobbering a working copy
    /// they had been editing is not something a save prompt should be able to
    /// do by accident.
    fn spawn_program_source_save(&self, path: String, bytes: Vec<u8>) {
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = match tokio::fs::try_exists(&path).await {
                Ok(true) => Err(format!("{path} already exists")),
                Ok(false) | Err(_) => tokio::fs::write(&path, &bytes)
                    .await
                    .map(|()| path.clone())
                    .map_err(|e| format!("could not write {path}: {e}")),
            };
            let _ = tx.send(BgEvent::ProgramSourceSaved(result));
        });
    }

    fn spawn_cmail_start(&mut self, username: String) {
        self.spawn_cmail_start_request(cs_api::CmailStartRequest::by_username(username));
    }

    fn spawn_cmail_start_request(&mut self, request: cs_api::CmailStartRequest) {
        let start = super::compose::next_form_id();
        if let Some(s) = held!(self, Cmail) {
            s.awaiting_start = Some(start);
        }
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .start_cmail_conversation(&request)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::CmailStarted { start, result });
        });
    }

    /// Jump to the C-Mail section and start/open a conversation with a specific
    /// user (from a DM notification or a profile). The start is idempotent
    /// server-side, so it reuses an existing thread or creates one; the
    /// resulting `CmailStarted` opens it.
    fn open_cmail_with(&mut self, username: String, user_id: Option<String>) {
        if self.keeps_a_draft() {
            return;
        }
        // Prefer the stable user id when we have one; fall back to username.
        let request = match user_id {
            Some(id) if !id.is_empty() => cs_api::CmailStartRequest::by_user_id(id),
            _ => cs_api::CmailStartRequest::by_username(username),
        };
        if matches!(self.current_root, Some(RootKind::Cmail)) {
            // Already in C-Mail: return to the list (this also tears down any open
            // stream) so the started conversation opens cleanly on top.
            if let Screen::Cmail(s) = &mut self.screen {
                s.mode = super::cmail::CmailMode::Conversations;
            }
            self.spawn_cmail_conversations();
        } else {
            self.goto_root(RootKind::Cmail);
        }
        if self.block_write_if_offline() {
            return;
        }
        self.spawn_cmail_start_request(request);
    }

    fn spawn_cmail_send(&self, conversation_id: String, content: String) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .send_cmail_message(&conversation_id, &content)
                .await
                .map(|sent| sent.reply)
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::CmailSent {
                conversation_id,
                content,
                result,
            });
        });
    }

    fn spawn_cmail_mark_read(&self, conversation_id: String) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            match client.mark_cmail_read(&conversation_id).await {
                Ok(()) => match client.list_cmail_conversations().await {
                    Ok(conversations) => {
                        let (count, latest_from) = cmail_unread_summary(&conversations);
                        let _ = tx.send(BgEvent::CmailUnread { count, latest_from });
                    }
                    Err(e) => {
                        let msg = note_api_err(&tx, e);
                        tracing::debug!(error = %msg, conversation_id, "cmail unread refresh failed");
                    }
                },
                Err(e) => {
                    let msg = note_api_err(&tx, e);
                    tracing::debug!(error = %msg, conversation_id, "mark_cmail_read failed");
                }
            }
        });
    }

    fn spawn_cmail_unread_once(&self) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            match client.list_cmail_conversations().await {
                Ok(conversations) => {
                    let (count, latest_from) = cmail_unread_summary(&conversations);
                    let _ = tx.send(BgEvent::CmailUnread { count, latest_from });
                }
                Err(e) => {
                    let msg = note_api_err(&tx, e);
                    tracing::debug!(error = %msg, "cmail unread one-shot failed");
                }
            }
        });
    }

    fn spawn_bookmarks_initial(&self) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .list_bookmarks(None, None)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::BookmarksInitial(result));
        });
    }

    fn spawn_bookmarks_more(&self, cursor: Option<String>) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .list_bookmarks(cursor.as_deref(), None)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::BookmarksMore {
                after: cursor,
                result,
            });
        });
    }

    fn spawn_delete_bookmark(&self, bookmark_id: String) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            match client.delete_bookmark(&bookmark_id).await {
                Ok(()) => {
                    let _ = tx.send(BgEvent::BookmarkRemoved);
                }
                Err(e) => {
                    let msg = note_api_err(&tx, e);
                    tracing::warn!(error = %msg, bookmark_id, "delete_bookmark failed");
                    let _ = tx.send(BgEvent::BookmarkRemoveFailed);
                }
            }
        });
    }

    fn spawn_bookmark_post(&self, post_id: String) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .bookmark_post(&post_id)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::BookmarkCreated(result));
        });
    }

    fn spawn_bookmark_reply(&self, reply_id: String) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .bookmark_reply(&reply_id)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::BookmarkCreated(result));
        });
    }

    /// Fetch the current watch state for an open post detail (human-driven: runs
    /// when the user opens the thread). Non-blocking; the indicator updates when
    /// `WatchStatus` lands.
    fn spawn_watch_status(&self, post_id: &str) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        let post_id = post_id.to_string();
        tokio::spawn(async move {
            let result = client
                .watch_status(&post_id)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::WatchStatus { post_id, result });
        });
    }

    /// Fetch the reader's attendance at a post's event (v0.9.8 § Attendance
    /// Status). Runs when an event post is opened or refreshed.
    fn spawn_attendance(&self, post_id: &str) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        let post_id = post_id.to_string();
        tokio::spawn(async move {
            let result = client
                .attendance(&post_id)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::Attendance {
                post_id,
                toggled: false,
                result,
            });
        });
    }

    /// Attend or stop attending (v0.9.8 § Attend, § Stop Attending). Both
    /// answer with the new status, so the result is an `Attendance` event.
    fn spawn_set_attending(&self, post_id: String, attend: bool) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = if attend {
                client.attend(&post_id).await
            } else {
                client.unattend(&post_id).await
            }
            .map_err(|e| attend_error(&e).unwrap_or_else(|| note_api_err(&tx, e)));
            let _ = tx.send(BgEvent::Attendance {
                post_id,
                toggled: true,
                result,
            });
        });
    }

    /// Load a page of a post's attendees (v0.9.8 § List Attendees).
    fn spawn_attendees(&self, post_id: String, cursor: Option<String>) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let more = cursor.is_some();
            let result = client
                .list_attendees(&post_id, cursor.as_deref(), Some(50))
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::Attendees {
                post_id,
                more,
                result,
            });
        });
    }

    /// Watch or unwatch a thread, reporting the authoritative new state via
    /// `WatchToggled`.
    fn spawn_set_thread_watch(&self, post_id: String, watch: bool) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = if watch {
                client.watch_thread(&post_id).await
            } else {
                client.unwatch_thread(&post_id).await
            }
            .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::WatchToggled { post_id, result });
        });
    }

    /// Warm the topics cache in the background: page through every topic with a
    /// gentle trickle so a later search covers them all without a foreground
    /// load. Self-paced and rate-limited; resumes through transient errors and
    /// gives up after a sustained outage (a manual refresh re-warms). Its pages
    /// carry the current epoch so a refresh can discard a superseded run.
    fn spawn_topics_prefetch(&self) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        let epoch_arc = self.topics_epoch.clone();
        let my_epoch = epoch_arc.load(Ordering::SeqCst);
        tokio::spawn(async move {
            // Settle so the warm-up doesn't compete with the initial feed load.
            tokio::time::sleep(Duration::from_secs(2)).await;
            let mut cursor: Option<String> = None;
            let mut errors: u32 = 0;
            loop {
                if epoch_arc.load(Ordering::SeqCst) != my_epoch {
                    return; // superseded by a refresh
                }
                match client.list_topics(cursor.as_deref(), Some(50)).await {
                    Ok((topics, next)) => {
                        errors = 0;
                        let complete = next.is_none();
                        let sent = tx.send(BgEvent::TopicsPrefetched {
                            epoch: my_epoch,
                            topics,
                            complete,
                        });
                        if sent.is_err() || complete {
                            return; // app gone, or all pages loaded
                        }
                        cursor = next;
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                    Err(e) => {
                        if tx.is_closed() {
                            return; // app gone — don't keep retrying
                        }
                        errors += 1;
                        tracing::debug!(error = %e, "topics prefetch page failed");
                        if errors >= 10 {
                            // Sustained failure (likely offline): stop the
                            // "loading…" hint with what we have; `r` retries.
                            let _ = tx.send(BgEvent::TopicsPrefetched {
                                epoch: my_epoch,
                                topics: Vec::new(),
                                complete: true,
                            });
                            return;
                        }
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                }
            }
        });
    }

    fn spawn_topic_feed_initial(&self, slug: &str) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        let slug = slug.to_string();
        tokio::spawn(async move {
            let result = client
                .list_topic_posts(&slug, None, None)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::TopicFeedInitial { slug, result });
        });
    }

    fn spawn_topic_feed_more(&self, slug: &str, cursor: Option<String>) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        let slug = slug.to_string();
        tokio::spawn(async move {
            let result = client
                .list_topic_posts(&slug, cursor.as_deref(), None)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::TopicFeedMore {
                slug,
                after: cursor,
                result,
            });
        });
    }

    fn spawn_guilds_initial(&self) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .list_guilds(None, None)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::GuildsInitial(result));
        });
    }

    fn spawn_guilds_more(&self, cursor: Option<String>) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .list_guilds(cursor.as_deref(), None)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::GuildsMore {
                after: cursor,
                result,
            });
        });
    }

    /// Ask GitHub whether a newer cs-tui exists, at most once a day, for as
    /// long as cs-tui runs.
    ///
    /// Fire and forget: nothing awaits this, no screen waits on it, and every
    /// failure is silent. The task wakes every [`crate::update::RECHECK_POLL`]
    /// and asks only when the shared once-a-day stamp says a check is due, so a
    /// session left open for a week still hears about a release, and several
    /// copies running at once still ask GitHub once a day between them.
    fn spawn_update_check(&self) {
        if !crate::config::get().update_check {
            return;
        }
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            loop {
                if let Some(event) = update_check_once().await {
                    if tx.send(event).is_err() {
                        return; // run loop gone
                    }
                }
                tokio::time::sleep(crate::update::RECHECK_POLL).await;
            }
        });
    }

    /// Re-read a guild's header and the caller's membership state.
    ///
    /// Split out from [`Self::spawn_guild_open`] so a refresh can correct the
    /// role and headcounts a membership write guessed at locally.
    fn spawn_guild_info(&self, slug: &str) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        let slug = slug.to_string();
        tokio::spawn(async move {
            let result = client
                .get_guild(&slug)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::GuildInfo { slug, result });
        });
    }

    /// Open a guild: fetch its header/membership and the first page of threads.
    fn spawn_guild_open(&self, slug: String) {
        self.spawn_guild_info(&slug);
        self.spawn_guild_tab_initial(&slug, GuildTab::Threads);
    }

    fn spawn_guild_tab_initial(&self, slug: &str, tab: GuildTab) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        let slug = slug.to_string();
        tokio::spawn(async move {
            match tab {
                GuildTab::Threads => {
                    let result = client
                        .list_guild_threads(&slug, None, None)
                        .await
                        .map_err(|e| note_api_err(&tx, e));
                    let _ = tx.send(BgEvent::GuildThreadsInitial { slug, result });
                }
                GuildTab::Members => {
                    let result = client
                        .list_guild_members(&slug, None, None)
                        .await
                        .map_err(|e| note_api_err(&tx, e));
                    let _ = tx.send(BgEvent::GuildMembersInitial { slug, result });
                }
            }
        });
    }

    fn spawn_guild_tab_more(&self, slug: &str, tab: GuildTab, cursor: Option<String>) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        let slug = slug.to_string();
        tokio::spawn(async move {
            match tab {
                GuildTab::Threads => {
                    let result = client
                        .list_guild_threads(&slug, cursor.as_deref(), None)
                        .await
                        .map_err(|e| note_api_err(&tx, e));
                    let _ = tx.send(BgEvent::GuildThreadsMore {
                        slug,
                        after: cursor,
                        result,
                    });
                }
                GuildTab::Members => {
                    let result = client
                        .list_guild_members(&slug, cursor.as_deref(), None)
                        .await
                        .map_err(|e| note_api_err(&tx, e));
                    let _ = tx.send(BgEvent::GuildMembersMore {
                        slug,
                        after: cursor,
                        result,
                    });
                }
            }
        });
    }

    fn spawn_guild_join(&self, slug: String) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .join_guild(&slug)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::GuildJoined { slug, result });
        });
    }

    /// Hand the profile badge to `slug` (§ Change Your Guild Badge). The guild
    /// the user was a member of becomes an apprenticeship rather than being
    /// left, so this never drops a membership.
    fn spawn_guild_promote(&self, slug: String) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .promote_guild(&slug)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::GuildPromoted { slug, result });
        });
    }

    /// Re-read the signed-in account's own guilds (§ List a User's Guilds).
    ///
    /// One unpaginated read of at most six rows. A failure is left to the
    /// screen to swallow: the prompts fall back to wording that names no other
    /// guild, which is a plainer question, not a broken one.
    fn spawn_own_guilds(&self) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .list_own_guilds()
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::OwnGuilds(result));
        });
    }

    fn spawn_guild_leave(&self, slug: String) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .leave_guild(&slug)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::GuildLeft { slug, result });
        });
    }

    fn spawn_detail_replies_initial(&self, post_id: &str) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        let post_id = post_id.to_string();
        tokio::spawn(async move {
            let result = client
                .list_replies(&post_id, None, None)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::DetailRepliesInitial { post_id, result });
        });
    }

    fn spawn_detail_replies_more(&self, post_id: &str, cursor: Option<String>) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        let post_id = post_id.to_string();
        tokio::spawn(async move {
            let result = client
                .list_replies(&post_id, cursor.as_deref(), None)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::DetailRepliesMore {
                post_id,
                after: cursor,
                result,
            });
        });
    }

    fn spawn_open_post_detail_by_id(
        &mut self,
        post_id: String,
        highlight_reply_id: Option<String>,
    ) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        let nav = self.next_nav();
        tokio::spawn(async move {
            let result = client
                .get_entry(&post_id)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::OpenPostDetail {
                nav,
                result,
                highlight_reply_id,
            });
        });
    }

    /// [`Self::spawn_open_post_detail_by_id`] for a post known only by its
    /// author and slug (§ Get User's Entry by Slug).
    fn spawn_open_post_detail_by_slug(&mut self, username: String, slug: String) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        let nav = self.next_nav();
        tokio::spawn(async move {
            let result = client
                .get_entry_by_slug(&username, &slug)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::OpenPostDetail {
                nav,
                result,
                highlight_reply_id: None,
            });
        });
    }

    /// Push a post-detail screen for `entry`, load its replies, and (when the
    /// terminal supports graphics) start fetching the post's inline image.
    fn enter_post_detail(&mut self, entry: Entry, highlight_reply_id: Option<String>) {
        let id = entry.post_id.clone();
        let has_event = entry.event.is_some();
        let mut screen = PostDetailScreen::new(entry);
        screen.highlight_reply_id = highlight_reply_id;
        self.push_screen(Screen::PostDetail(screen));
        self.spawn_detail_replies_initial(&id);
        // Resolve the watch indicator (subscribed to thread_reply notifications?).
        self.spawn_watch_status(&id);
        // An event post also shows who is going and whether the reader is.
        if has_event {
            self.spawn_attendance(&id);
        }
        // Kick off the fetch for the post's own image now; the replies' images
        // follow once `DetailRepliesInitial` lands. Both are decoded and drawn
        // inline by the render pass as they scroll into view.
        self.ensure_detail_images_fetched();
    }

    fn spawn_fetch_image(&self, owner: ImageOwner, url: String) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        self.images_in_flight.set(self.images_in_flight.get() + 1);
        tokio::spawn(async move {
            let result = client.fetch_image(&url).await.map_err(|e| e.to_string());
            let _ = tx.send(BgEvent::ImageFetched { owner, url, result });
        });
    }

    /// Whether mpv is usable, probed once (spawns `mpv --version`) and cached.
    /// The probe blocks on a subprocess, so run it via `block_in_place` to avoid
    /// stalling the event loop on the first play attempt.
    fn mpv_available(&mut self) -> bool {
        *self
            .mpv_available
            .get_or_insert_with(|| tokio::task::block_in_place(super::player::mpv_available))
    }

    /// Whether a YouTube resolver (yt-dlp/youtube-dl) is usable, probed once.
    /// Same blocking-subprocess caveat as [`Self::mpv_available`].
    fn ytdlp_available(&mut self) -> bool {
        *self
            .ytdlp_available
            .get_or_insert_with(|| tokio::task::block_in_place(super::player::ytdlp_available))
    }

    /// Handle `p` on a screen given the track under the cursor: play it, switch
    /// to it, or — when it's already the current track, or there's no track here
    /// — toggle pause on whatever is playing.
    fn play_pressed(&mut self, track: Option<super::audio::JukeboxTrack>) {
        match track {
            Some(t) => {
                if self.now_playing.as_ref().is_some_and(|h| h.url == t.url) {
                    self.player_toggle_pause();
                } else {
                    self.start_playback(t);
                }
            }
            None => {
                if self.now_playing.is_some() {
                    self.player_toggle_pause();
                } else {
                    self.toast = Some(Toast::warning("no jukebox track here"));
                }
            }
        }
    }

    /// Start (or replace) playback of `track` via the mpv background player,
    /// recording it in the play history (so `<` can return to it).
    fn start_playback(&mut self, track: super::audio::JukeboxTrack) {
        self.start_playback_at(track, true);
    }

    /// [`Self::start_playback`], minus the history push — used when the track
    /// IS a history entry (`<` / `>` navigation), where re-pushing would
    /// duplicate it and orphan the forward entries.
    fn start_playback_at(&mut self, track: super::audio::JukeboxTrack, push_history: bool) {
        if !self.mpv_available() {
            self.toast = Some(Toast::warning(
                "install mpv to play audio · o opens it in your browser",
            ));
            return;
        }
        // mpv needs yt-dlp to resolve YouTube; without it playback would fail
        // instantly, so warn rather than flash an empty now-playing bar.
        if super::audio::is_youtube(&track.url) && !self.ytdlp_available() {
            self.toast = Some(Toast::warning(
                "install yt-dlp to play YouTube tracks · o opens it in your browser",
            ));
            return;
        }
        // Replace any current track (its task still emits PlaybackEnded for the
        // old token, which the handler ignores once the token has moved on).
        if let Some(handle) = self.now_playing.take() {
            handle.stop();
        }
        self.next_play_token += 1;
        let token = self.next_play_token;
        match super::player::play(
            &track.url,
            track.artist.clone(),
            track.title.clone(),
            token,
            self.player_volume,
            self.bg_tx.clone(),
        ) {
            Ok(handle) => {
                self.now_playing = Some(handle);
                if push_history {
                    self.push_play_history(track);
                }
            }
            Err(e) => {
                tracing::debug!(error = %e, "failed to spawn mpv");
                self.toast = Some(Toast::warning("couldn't start mpv"));
            }
        }
    }

    /// Append a successfully started track to the play history and point the
    /// cursor at it. Starting a new track while rewound into history abandons
    /// the forward entries (the usual media-player branching rule); replaying
    /// the track already at the cursor is a no-op so pause-style restarts
    /// don't pile up duplicates.
    fn push_play_history(&mut self, track: super::audio::JukeboxTrack) {
        if self.play_history.get(self.play_history_pos) == Some(&track) {
            return;
        }
        self.play_history.truncate(self.play_history_pos + 1);
        self.play_history.push(track);
        if self.play_history.len() > PLAY_HISTORY_CAP {
            self.play_history.remove(0);
        }
        self.play_history_pos = self.play_history.len() - 1;
    }

    /// `<` — replay the previous track from the play history.
    fn player_prev(&mut self) {
        if self.play_history_pos > 0 && !self.play_history.is_empty() {
            self.play_history_pos -= 1;
            let track = self.play_history[self.play_history_pos].clone();
            self.start_playback_at(track, false);
        } else {
            self.toast = Some(Toast::warning("no previous track"));
        }
    }

    /// `>` — skip forward: through the history when `<` rewound into it,
    /// otherwise to a fresh random pick from the shuffle pool. The skip is
    /// just a pick, not a mode change — shuffle stays however it was.
    fn player_next(&mut self) {
        if self.play_history_pos + 1 < self.play_history.len() {
            self.play_history_pos += 1;
            let track = self.play_history[self.play_history_pos].clone();
            self.start_playback_at(track, false);
            return;
        }
        let current = self.now_playing.as_ref().map(|h| h.url.clone());
        if self.shuffle {
            // Full machinery: refills, the pending latch, disarm on failure.
            self.shuffle_advance(current.as_deref());
        } else {
            // One-shot random pick; with no material, point at shuffle rather
            // than silently spinning up its refill walk for a single skip.
            let youtube = self.ytdlp_available();
            self.shuffle_pool.set_youtube_playable(youtube);
            match self.shuffle_pool.pick(current.as_deref()) {
                Some(track) => self.start_playback(track),
                None => {
                    self.toast = Some(Toast::warning(
                        "no other jukebox tracks known yet · S starts shuffle",
                    ));
                }
            }
        }
    }

    fn player_toggle_pause(&mut self) {
        if let Some(handle) = self.now_playing.as_mut() {
            handle.toggle_pause();
        }
    }

    fn player_stop(&mut self) {
        if let Some(handle) = self.now_playing.take() {
            handle.stop();
            // An explicit stop also ends shuffle — "keep playing random
            // tracks" is exactly what the user just declined.
            if self.shuffle {
                self.shuffle = false;
                self.toast = Some(Toast::confirmation("stopped · shuffle off"));
            } else {
                self.toast = Some(Toast::confirmation("stopped"));
            }
        }
    }

    /// Toggle shuffle mode (`S`). Turning it on mid-track lets the current
    /// song finish and chains from there; turning it on while idle starts a
    /// random jukebox track right away — the "jukebox radio" entry point.
    fn toggle_shuffle(&mut self) {
        if self.shuffle {
            self.shuffle = false;
            self.shuffle_pool.pending_play = false;
            // Cancel any in-flight refill walk: bumping the epoch makes the
            // task bail at its next page (and its result be dropped), so the
            // inflight flag can be reset here without risking a stale event
            // flipping state later.
            self.shuffle_epoch.fetch_add(1, Ordering::SeqCst);
            self.shuffle_pool.fetch_inflight = false;
            self.toast = Some(Toast::confirmation("shuffle off"));
            return;
        }
        // Without mpv shuffle could never play anything; say so instead of
        // turning on a mode that silently does nothing. yt-dlp is only needed
        // for YouTube tracks: a website upload (v0.9.0 `latex`) is a direct
        // MP3, so without it shuffle plays those and skips the rest.
        if !self.mpv_available() {
            self.toast = Some(Toast::warning("install mpv to use shuffle"));
            return;
        }
        self.shuffle = true;
        self.shuffle_suspect_ends = 0;
        // Re-enabling is an explicit "try again", even if the last refill walk
        // came up dry.
        self.shuffle_pool.retry_refills();
        if self.now_playing.is_some() {
            self.toast = Some(Toast::confirmation(match self.shuffle_pool.genre() {
                Some(genre) => format!("shuffle on · {genre} only"),
                None => "shuffle on".to_string(),
            }));
            if self.shuffle_pool.needs_refill() {
                self.spawn_shuffle_refill();
            }
        } else {
            self.shuffle_advance(None);
        }
    }

    /// Start the next random jukebox track, topping the pool up in the
    /// background when it runs low. `just_ended` is the URL of the track whose
    /// end triggered the chain, so the pick can avoid an instant repeat (the
    /// handle is already taken out of `now_playing` by then). With an empty
    /// pool, latch `pending_play` so the refill's arrival starts playback.
    fn shuffle_advance(&mut self, just_ended: Option<&str>) {
        let youtube = self.ytdlp_available();
        self.shuffle_pool.set_youtube_playable(youtube);
        match self.shuffle_pool.pick(just_ended) {
            Some(track) => {
                self.start_playback(track);
                if self.now_playing.is_none() {
                    // start_playback bailed (player gone mid-session, spawn
                    // failure). No PlaybackEnded will ever arrive to continue
                    // the chain, so don't leave a dead mode armed and
                    // invisible.
                    self.shuffle = false;
                    self.toast = Some(Toast::warning("shuffle off: couldn't start playback"));
                } else if self.shuffle_pool.needs_refill() {
                    self.spawn_shuffle_refill();
                }
            }
            None if self.shuffle_pool.fetch_inflight => {
                self.shuffle_pool.pending_play = true;
                self.toast = Some(Toast::confirmation(shuffle_hunting(
                    self.shuffle_pool.genre(),
                )));
            }
            None if self.shuffle_pool.needs_refill() => {
                self.shuffle_pool.pending_play = true;
                self.toast = Some(Toast::confirmation(shuffle_hunting(
                    self.shuffle_pool.genre(),
                )));
                self.spawn_shuffle_refill();
            }
            None => {
                // Empty pool and the last walk was dry: the feed has no (new)
                // jukebox posts to offer. Turn the mode back off rather than
                // leaving it armed and silent.
                self.shuffle = false;
                let genre = self
                    .shuffle_pool
                    .genre()
                    .map(|g| format!(" {g}"))
                    .unwrap_or_default();
                self.toast = Some(Toast::warning(if youtube {
                    format!("shuffle off: no{genre} jukebox posts found")
                } else {
                    format!("shuffle off: no{genre} tracks found that play without yt-dlp")
                }));
            }
        }
    }

    /// Walk a few pages of the jukebox in the background (`GET /v1/posts?audio=1`,
    /// v0.9.8 § List Entries), collecting tracks for the shuffle pool. Before
    /// v0.9.8 this walked the whole feed and kept the few posts that had a
    /// track; now every entry on a page has one. Bounded (at most
    /// [`super::shuffle::REFILL_MAX_PAGES`] pages per walk, early-out at
    /// [`super::shuffle::REFILL_TARGET`] finds) and paced, on top of the
    /// client's own per-endpoint rate limiting — shuffle must stay a music
    /// mode, not a crawler.
    fn spawn_shuffle_refill(&mut self) {
        if self.shuffle_pool.fetch_inflight {
            return;
        }
        self.shuffle_pool.fetch_inflight = true;
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        let mut cursor = self.shuffle_pool.cursor.clone();
        // Generation guard: logout / toggling shuffle off bumps the epoch, so
        // a superseded walk stops fetching and its result is dropped by the
        // handler instead of repopulating a cleared pool.
        let epoch_ref = Arc::clone(&self.shuffle_epoch);
        let epoch = epoch_ref.load(Ordering::SeqCst);
        // Without yt-dlp, a walk counts only tracks that can play, or it would
        // stop at its target on YouTube links shuffle will never pick.
        let youtube = self.shuffle_pool.youtube_playable();
        // The genre filter runs server-side (v0.9.8 § List Entries) and again
        // here, so the pool's rule and the walk's cannot disagree.
        let genre = self.shuffle_pool.genre().map(str::to_string);
        let mut filter = ShufflePool::new();
        filter.set_genre(genre.clone());
        tokio::spawn(async move {
            let mut found: Vec<super::audio::JukeboxTrack> = Vec::new();
            for page in 0..super::shuffle::REFILL_MAX_PAGES {
                if page > 0 {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                if epoch_ref.load(Ordering::SeqCst) != epoch {
                    return;
                }
                match client
                    .list_jukebox(cursor.as_deref(), Some(50), genre.as_deref())
                    .await
                {
                    Ok((entries, next)) => {
                        found.extend(
                            entries
                                .iter()
                                .filter(|e| filter.admits(e))
                                // Never a track behind a content warning.
                                .filter_map(|e| {
                                    super::audio::jukebox_track(super::cw::listed_attachments(e))
                                })
                                .filter(|t| youtube || !super::audio::is_youtube(&t.url)),
                        );
                        cursor = next;
                        if cursor.is_none() || found.len() >= super::shuffle::REFILL_TARGET {
                            break;
                        }
                    }
                    Err(e) => {
                        let msg = note_api_err(&tx, e);
                        // A partial walk that found tracks still counts; only
                        // a walk that produced nothing surfaces as an error.
                        if found.is_empty() {
                            let _ = tx.send(BgEvent::ShuffleTracks {
                                epoch,
                                result: Err(msg),
                            });
                            return;
                        }
                        break;
                    }
                }
            }
            let _ = tx.send(BgEvent::ShuffleTracks {
                epoch,
                result: Ok((found, cursor)),
            });
        });
    }

    fn player_volume(&mut self, delta: i64) {
        if let Some(handle) = self.now_playing.as_mut() {
            handle.step_volume(delta);
            self.player_volume = handle.volume;
        }
    }

    fn spawn_unread_count_once(&self) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        let epoch = self.unread_epoch.load(Ordering::SeqCst);
        tokio::spawn(async move {
            match client.unread_notification_count().await {
                Ok(n) => {
                    let _ = tx.send(BgEvent::UnreadCount(epoch, n));
                }
                Err(e) => {
                    let msg = note_api_err(&tx, e);
                    tracing::debug!(error = %msg, "unread_count one-shot failed");
                }
            }
        });
    }

    /// Re-read the unread count to converge on truth following an optimistic
    /// mark-read.
    ///
    /// This used to sleep past the endpoint's 5 second cache, because under
    /// v0.8.4 an immediate read returned the pre-mark value and clobbered the
    /// optimistic update. § Unread Count reversed that: "Marking anything read
    /// clears the cache, so the count drops immediately." So the read can go
    /// out at once, which also lets the status line report the remainder
    /// straight after a mark-all that hit the server's 5,000 ceiling instead of
    /// waiting out a delay that no longer buys anything.
    fn spawn_unread_count_resync(&self) {
        // This read is the authority on the count after a local change, so it
        // invalidates every poll issued before it.
        let epoch = self.unread_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            match client.unread_notification_count().await {
                Ok(n) => {
                    let _ = tx.send(BgEvent::UnreadCount(epoch, n));
                }
                Err(e) => {
                    let msg = note_api_err(&tx, e);
                    tracing::debug!(error = %msg, "unread_count resync failed");
                }
            }
        });
    }

    /// The profile on screen, for tagging a request made from it. Anything
    /// other than a profile screen tags as nobody in particular, so its answer
    /// is dropped by every profile.
    fn current_profile_target(&self) -> ProfileTarget {
        match &self.screen {
            Screen::Profile(s) => s.target(),
            _ => ProfileTarget::User(String::new()),
        }
    }

    fn spawn_profile_user_me(&self) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .get_own_profile()
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::ProfileUser {
                target: ProfileTarget::Own,
                result,
            });
        });
    }

    fn spawn_profile_user(&self, username: String) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .get_profile(&username)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::ProfileUser {
                target: ProfileTarget::User(username),
                result,
            });
        });
    }

    fn spawn_profile_tab_fetch(
        &self,
        tab: ProfileTab,
        username: String,
        user_id: Option<String>,
        cursor: Option<String>,
        target: ProfileTarget,
    ) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            match tab {
                ProfileTab::Info => {} // Info uses the User fetch.
                ProfileTab::Posts => {
                    let result = client
                        .list_user_posts(&username, cursor.as_deref(), None)
                        .await
                        .map_err(|e| note_api_err(&tx, e));
                    let _ = tx.send(BgEvent::ProfilePosts {
                        target,
                        after: cursor,
                        result,
                    });
                }
                ProfileTab::Replies => {
                    let result = client
                        .list_user_replies(&username, cursor.as_deref(), None)
                        .await
                        .map_err(|e| note_api_err(&tx, e));
                    let _ = tx.send(BgEvent::ProfileReplies {
                        target,
                        after: cursor,
                        result,
                    });
                }
                ProfileTab::Followers => {
                    let result = client
                        .list_follows(
                            FollowsDirection::Followers,
                            user_id.as_deref(),
                            cursor.as_deref(),
                            None,
                        )
                        .await
                        .map_err(|e| note_api_err(&tx, e));
                    let _ = tx.send(BgEvent::ProfileFollowers {
                        target,
                        after: cursor,
                        result,
                    });
                }
                ProfileTab::Following => {
                    let result = client
                        .list_follows(
                            FollowsDirection::Following,
                            user_id.as_deref(),
                            cursor.as_deref(),
                            None,
                        )
                        .await
                        .map_err(|e| note_api_err(&tx, e));
                    let _ = tx.send(BgEvent::ProfileFollowing {
                        target,
                        after: cursor,
                        result,
                    });
                }
                ProfileTab::Guilds => {
                    // `cursor` means nothing here: § List a User's
                    // Guilds answers with every guild at once, so each result
                    // replaces the tab rather than extending it.
                    let result = client
                        .list_user_guilds(&username)
                        .await
                        .map_err(|e| note_api_err(&tx, e));
                    let _ = tx.send(BgEvent::ProfileGuilds { target, result });
                }
            }
        });
    }

    fn spawn_toggle_follow(&self, user_id: String, follow_id: Option<String>) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        let target = self.current_profile_target();
        tokio::spawn(async move {
            if let Some(fid) = follow_id {
                // Currently following — unfollow.
                let result = client
                    .unfollow(&fid)
                    .await
                    .map(|()| None)
                    .map_err(|e| note_api_err(&tx, e));
                let _ = tx.send(BgEvent::ProfileFollowToggled { target, result });
            } else {
                // Not following — follow.
                let result = client
                    .follow_user(&user_id)
                    .await
                    .map(Some)
                    .map_err(|e| note_api_err(&tx, e));
                let _ = tx.send(BgEvent::ProfileFollowToggled { target, result });
            }
        });
    }

    /// `form` is the edit form this came from, `None` for a pin.
    fn spawn_update_own_profile(&self, update: ProfileUpdate, form: Option<u64>) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .update_own_profile(&update)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::ProfileUpdated { form, result });
        });
    }

    /// Launch the external editor on `initial` (off the runtime thread), pausing
    /// the input reader so the editor owns the terminal exclusively (otherwise it
    /// loses keystrokes that then replay onto the TUI). Returns the edited content
    /// or an error string. Only reached on the `external_editor_set()` path.
    async fn run_editor(&mut self, initial: String) -> Result<String, String> {
        self.input_paused.store(true, Ordering::SeqCst);
        let result = tokio::task::spawn_blocking(move || launch_editor(&initial, ".md"))
            .await
            .map_err(|e| format!("editor task panicked: {e}"))
            .and_then(|r| r.map_err(|e| e.to_string()));
        self.input_paused.store(false, Ordering::SeqCst);
        // The editor re-entered a blank alternate screen; force a full repaint.
        self.force_clear = true;
        result
    }

    /// Whether the user opted into an external editor by setting `editor` in the
    /// config. When unset (the default) the built-in editor is used. The implicit
    /// `$VISUAL`/`$EDITOR` auto-launch was deliberately dropped: an environment
    /// editor that GUI-forks or is missing was the cause of "compose flashes and
    /// does nothing", so shelling out is now opt-in only.
    fn external_editor_set() -> bool {
        crate::config::get().editor.is_some()
    }

    fn toast_editor_failed(&mut self, err: &str) {
        tracing::warn!(error = %err, "compose: external editor failed");
        self.toast = Some(Toast::warning(
            "editor failed — check the `editor` config (GUI editors need a blocking flag, e.g. `code --wait`)",
        ));
    }

    fn toast_editor_empty(&mut self) {
        self.toast = Some(Toast::warning("editor returned nothing — post discarded"));
    }

    async fn start_compose(&mut self, kind: ComposeKind, prefill: String) {
        if self.reopen_unsent_compose(&kind) {
            return;
        }
        if kind == ComposeKind::NewEntry {
            self.spawn_public_by_default_load();
        }
        if Self::external_editor_set() {
            match self.run_editor(prefill).await {
                Ok(content) if !content.trim().is_empty() => {
                    let screen = self.new_compose(kind, content);
                    self.push_screen(Screen::Compose(screen));
                }
                Ok(_) => self.toast_editor_empty(),
                Err(msg) => self.toast_editor_failed(&msg),
            }
            return;
        }
        let screen = EditorScreen::new(
            EditorPurpose::NewBody {
                kind,
                prefill_topics: Vec::new(),
            },
            &prefill,
        );
        self.push_screen(Screen::Editor(screen));
    }

    /// The options screen for a body just written. A new post starts out as
    /// public or private as the account's own setting says; the reader still
    /// sees which before it is sent.
    fn new_compose(&self, kind: ComposeKind, content: String) -> ComposeScreen {
        let public = kind == ComposeKind::NewEntry && self.public_by_default;
        let mut screen = ComposeScreen::new(kind, content);
        screen.is_public |= public;
        screen
    }

    /// Read "default new posts to public" while the post is being written. Read
    /// every time, since the website can change it too; § Get Settings has no
    /// rate limit.
    fn spawn_public_by_default_load(&self) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            match client.get_settings().await {
                Ok(s) => {
                    let on = s.default_public_post.unwrap_or(false);
                    let _ = tx.send(BgEvent::PublicByDefault(on));
                }
                Err(e) => {
                    let msg = note_api_err(&tx, e);
                    tracing::debug!(error = %msg, "default post visibility load failed");
                }
            }
        });
    }

    /// Put text on the reader's clipboard and say so.
    fn copy_text(&mut self, text: &str) {
        // OSC 52 has no reply, so a terminal that ignores it looks exactly like
        // one that acted. The toast says what we did, not what the terminal did
        // with it.
        self.toast = Some(match super::clipboard::copy(text) {
            Ok(true) => Toast::confirmation("copied"),
            Ok(false) => Toast::warning("too long to copy"),
            Err(e) => {
                tracing::debug!(error = %e, "clipboard write failed");
                Toast::warning("couldn't copy")
            }
        });
    }

    /// Apply a built-in editor save, routing its content to the next screen by
    /// the editor's purpose: a fresh body opens the compose confirm view; a
    /// Ctrl+E re-edit returns to the compose screen it came from.
    fn editor_save(&mut self) {
        let (content, purpose) = match &self.screen {
            Screen::Editor(s) => (s.content(), s.purpose().clone()),
            _ => return,
        };
        match purpose {
            EditorPurpose::NewBody {
                kind,
                prefill_topics,
            } => {
                let mut screen = self.new_compose(kind, content);
                if !prefill_topics.is_empty() {
                    screen.topics_input = prefill_topics.join(", ");
                }
                // Replace the editor with the confirm screen; back_stack already
                // holds the originating screen, so Esc from Compose returns there.
                self.screen = Screen::Compose(screen);
            }
            EditorPurpose::EditBody { kind } => {
                // Same replace-the-editor step as a fresh body, minus the topic
                // prefill: an edit kind carries a snapshot of what it is
                // editing and the compose screen fills every field from that.
                self.screen = Screen::Compose(ComposeScreen::new(kind, content));
            }
            EditorPurpose::ReEditBody => {
                // The compose screen we re-edited is the top of the back stack.
                self.pop_screen();
                if let Screen::Compose(c) = &mut self.screen {
                    c.content = content;
                    c.error = None;
                }
            }
            EditorPurpose::CmailMessage { conversation_id } => {
                // The editor is an expanded surface for the inline composer: its
                // text returns to the draft for a final review, and Enter there
                // sends it. (conversation_id is implicit — only one is open.)
                let _ = conversation_id;
                self.pop_screen();
                match &mut self.screen {
                    Screen::Cmail(s) => s.set_draft_and_focus(content),
                    _ => self.copy_text(&content),
                }
                // `set_draft_and_focus` doesn't go through `handle_key`, so it
                // can't emit an intent; ask the screen directly whether the
                // draft it came back with is worth publishing again.
                if let Screen::Cmail(s) = &self.screen {
                    if let Some(id) = s.typing_conversation().map(str::to_string) {
                        self.note_cmail_typing(id);
                    }
                }
            }
            EditorPurpose::CircMessage { room_id } => {
                let _ = room_id;
                self.pop_screen();
                match &mut self.screen {
                    Screen::Circ(s) => s.set_draft_and_focus(content),
                    _ => self.copy_text(&content),
                }
            }
        }
    }

    /// Re-edit the body of the active compose screen (Ctrl+E), preserving the
    /// title/slug/topics/visibility fields. Uses the built-in editor by default,
    /// or the configured external editor.
    async fn re_edit_compose(&mut self) {
        let Screen::Compose(s) = &self.screen else {
            return;
        };
        let current = s.content.clone();
        if Self::external_editor_set() {
            match self.run_editor(current).await {
                Ok(content) => {
                    if let Screen::Compose(s) = &mut self.screen {
                        s.content = content;
                        s.error = None;
                    }
                }
                Err(msg) => self.toast_editor_failed(&msg),
            }
            return;
        }
        let screen = EditorScreen::new(EditorPurpose::ReEditBody, &current);
        self.push_screen(Screen::Editor(screen));
    }

    fn spawn_compose_submit(&self) {
        let (form, kind, content, title, slug, topics, attachments, new_entry, event, entry_edit) =
            match &self.screen {
                Screen::Compose(s) => (
                    s.id,
                    s.kind.clone(),
                    s.content.clone(),
                    s.title_to_send(),
                    s.slug_to_send(),
                    s.parse_topics(),
                    // Already validated by `try_submit`, which refuses to submit
                    // a track it could not parse.
                    s.attachments_to_send(),
                    // Everything a new entry carries, its event and the
                    // replies switch included (v0.9.8).
                    s.new_entry_to_send(),
                    // A guild thread's event, likewise already checked.
                    s.event_to_send(),
                    // The only correct source for an entry edit: it diffs against
                    // the snapshot the kind carries, so untouched fields are
                    // omitted and the server leaves them alone (§ Edit Entry).
                    s.entry_edit(),
                ),
                _ => return,
            };
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            match kind {
                ComposeKind::NewEntry => {
                    let result = client
                        .create_entry(&new_entry)
                        .await
                        .map(|created| (created.post_id, created.slug))
                        .map_err(|e| note_api_err(&tx, e));
                    let _ = tx.send(BgEvent::EntryCreated { form, result });
                }
                ComposeKind::Reply {
                    post_id,
                    parent_reply_id,
                } => {
                    let result = client
                        .create_reply(&post_id, &content, parent_reply_id.as_deref(), &attachments)
                        .await
                        .map_err(|e| reply_error_text(&e).unwrap_or_else(|| note_api_err(&tx, e)));
                    let _ = tx.send(BgEvent::ReplyCreated {
                        form,
                        post_id,
                        result,
                    });
                }
                ComposeKind::NewNote => {
                    let result = client
                        .create_note(&content, &topics)
                        .await
                        .map_err(|e| note_api_err(&tx, e));
                    let _ = tx.send(BgEvent::NoteSaved { form, result });
                }
                ComposeKind::UpdateNote { note_id, .. } => {
                    let result = client
                        .update_note(&note_id, &content, &topics)
                        .await
                        .map(|()| note_id)
                        .map_err(|e| note_api_err(&tx, e));
                    let _ = tx.send(BgEvent::NoteSaved { form, result });
                }
                ComposeKind::GuildThread { guild_slug } => {
                    let result = client
                        .create_guild_thread(
                            &guild_slug,
                            &content,
                            title.as_deref(),
                            slug.as_deref(),
                            &topics,
                            event.as_ref(),
                        )
                        .await
                        .map(|created| created.post_id)
                        .map_err(|e| note_api_err(&tx, e));
                    let _ = tx.send(BgEvent::GuildThreadCreated {
                        form,
                        slug: guild_slug,
                        result,
                    });
                }
                ComposeKind::EditEntry { post_id, .. } => {
                    // `try_submit` already refused an edit that changed
                    // nothing, so the patch is non-empty by the time it is here.
                    let Some(edit) = entry_edit else {
                        return;
                    };
                    let result = client
                        .edit_entry(&post_id, &edit)
                        .await
                        .map(|_| post_id)
                        .map_err(|e| note_api_err(&tx, e));
                    let _ = tx.send(BgEvent::EntryEdited {
                        form,
                        edit: Box::new(edit),
                        result,
                    });
                }
                ComposeKind::EditReply { reply_id, .. } => {
                    let result = client
                        .edit_reply(&reply_id, &content)
                        .await
                        .map(|_| reply_id)
                        .map_err(|e| note_api_err(&tx, e));
                    let _ = tx.send(BgEvent::ReplyEdited {
                        form,
                        content,
                        result,
                    });
                }
            }
        });
    }

    fn spawn_delete_entry(&self, post_id: String) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .delete_entry(&post_id)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::EntryDeleted { post_id, result });
        });
    }

    async fn start_compose_note_edit(
        &mut self,
        note_id: String,
        prefill: String,
        topics: Vec<String>,
    ) {
        let kind = ComposeKind::UpdateNote {
            note_id,
            topics: topics.clone(),
        };
        if self.reopen_unsent_compose(&kind) {
            return;
        }
        if Self::external_editor_set() {
            match self.run_editor(prefill).await {
                Ok(content) if !content.trim().is_empty() => {
                    let mut screen = ComposeScreen::new(kind, content);
                    screen.topics_input = topics.join(", ");
                    self.push_screen(Screen::Compose(screen));
                }
                Ok(_) => self.toast_editor_empty(),
                Err(msg) => self.toast_editor_failed(&msg),
            }
            return;
        }
        let screen = EditorScreen::new(
            EditorPurpose::NewBody {
                kind,
                prefill_topics: topics,
            },
            &prefill,
        );
        self.push_screen(Screen::Editor(screen));
    }

    fn spawn_notes_initial(&self) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .list_notes(None, None)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::NotesInitial(result));
        });
    }

    fn spawn_notes_more(&self, cursor: Option<String>) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .list_notes(cursor.as_deref(), None)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::NotesMore {
                after: cursor,
                result,
            });
        });
    }

    fn spawn_note_revisions(&self, note_id: String, cursor: Option<String>) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let more = cursor.is_some();
            let result = client
                .list_note_revisions(&note_id, cursor.as_deref(), None)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::NoteRevisions {
                note_id,
                more,
                result,
            });
        });
    }

    fn spawn_settings_load(&self) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .get_settings()
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::SettingsLoaded(result));
        });
    }

    fn spawn_settings_save(&self, update: SettingsUpdate) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .update_settings(&update)
                .await
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::SettingsSaved(result));
        });
    }

    /// Push the current follow/mute sets into every topic screen that is open.
    fn push_topic_prefs(&mut self) {
        for screen in std::iter::once(&mut self.screen).chain(&mut self.back_stack) {
            match screen {
                Screen::Topics(s) => {
                    s.set_topic_prefs(self.topic_follows.clone(), self.topic_mutes.clone());
                }
                Screen::TopicFeed(s) => {
                    let followed = self.topic_follows.contains(&s.slug);
                    let muted = self.topic_mutes.contains(&s.slug);
                    s.set_topic_state(followed, muted);
                }
                _ => {}
            }
        }
    }

    /// Whether the account's own lists have arrived, so that a toggle changes
    /// them rather than replacing them. Says so when not, and asks for them if
    /// nothing has.
    fn topic_prefs_ready(&mut self) -> bool {
        if !self.topic_prefs_known {
            self.toast = Some(Toast::warning(
                "still loading your topics · try again in a moment",
            ));
            self.load_topic_prefs();
        }
        self.topic_prefs_known
    }

    /// Fetch the topic lists, unless that is done or under way.
    fn load_topic_prefs(&mut self) {
        if !self.topic_prefs_loaded {
            self.topic_prefs_loaded = true;
            self.spawn_topic_prefs_load();
        }
    }

    /// A topic was followed or muted here: show it and save it.
    fn topic_prefs_toggled(&mut self) {
        // A load already on its way holds the list from before this change.
        self.topic_prefs_epoch = self.topic_prefs_epoch.wrapping_add(1);
        self.push_topic_prefs();
        self.save_topic_prefs();
    }

    /// Save the lists that changed, one request at a time.
    fn save_topic_prefs(&mut self) {
        if self.topic_prefs_saving || self.topic_prefs_unsaved == (false, false) {
            return;
        }
        let (follows, mutes) = std::mem::take(&mut self.topic_prefs_unsaved);
        self.topic_prefs_saving = true;
        self.spawn_save_topic_prefs(SettingsUpdate {
            followed_topics: follows.then(|| self.topic_follows.clone()),
            muted_topics: mutes.then(|| self.topic_mutes.clone()),
            ..Default::default()
        });
    }

    /// Fetch the user's followed/muted topic slugs from settings (lazy, once).
    fn spawn_topic_prefs_load(&self) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        let epoch = self.topic_prefs_epoch;
        tokio::spawn(async move {
            let result = client
                .get_settings()
                .await
                .map(|s| {
                    (
                        s.followed_topics.unwrap_or_default(),
                        s.muted_topics.unwrap_or_default(),
                    )
                })
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::TopicPrefsLoaded { epoch, result });
        });
    }

    /// PATCH a follow/mute change to settings (the optimistic local change was
    /// already applied; a failure triggers a resync).
    fn spawn_save_topic_prefs(&self, update: SettingsUpdate) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            let result = client
                .update_settings(&update)
                .await
                .map(|_| ())
                .map_err(|e| note_api_err(&tx, e));
            let _ = tx.send(BgEvent::TopicPrefsSaved(result));
        });
    }

    fn spawn_delete_note(&self, note_id: String) {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(async move {
            match client.delete_note(&note_id).await {
                Ok(()) => {
                    let _ = tx.send(BgEvent::NoteDeleted(Ok(())));
                }
                Err(e) => {
                    let msg = note_api_err(&tx, e);
                    tracing::warn!(error = %msg, note_id, "delete_note failed");
                    let _ = tx.send(BgEvent::NoteDeleted(Err(msg)));
                }
            }
        });
    }

    fn spawn_unread_count_poller(&self) -> tokio::task::AbortHandle {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        let wake = self.offline_notify.clone();
        let unread_epoch = self.unread_epoch.clone();
        let online_delay = crate::config::get().notifications_refresh_secs;
        tokio::spawn(async move {
            // Brief settle delay so the initial render lands before the first poll.
            tokio::time::sleep(Duration::from_secs(3)).await;
            // Doubles as a connectivity / session heartbeat: a successful poll
            // clears the offline marker, while a failure is funnelled through
            // `note_api_err` exactly like every instrumented request — so a
            // transport drop raises the offline marker and a terminal 401 logs
            // an *idle* user out (the poller is their only traffic). While
            // offline we poll faster (5s vs the configured interval), and a
            // `wake` notification cuts the sleep short so the marker clears
            // promptly on reconnect.
            loop {
                // Read the generation BEFORE the request: if a mark-read
                // happens while it is in flight, this answer is stale and the
                // handler drops it rather than restoring the old badge.
                let epoch = unread_epoch.load(Ordering::SeqCst);
                let next_delay = match client.unread_notification_count().await {
                    Ok(n) => {
                        if tx.send(BgEvent::UnreadCount(epoch, n)).is_err() {
                            return; // app gone
                        }
                        online_delay
                    }
                    Err(e) => {
                        let transport = e.is_transport();
                        let msg = note_api_err(&tx, e);
                        tracing::debug!(error = %msg, "unread_count poll failed");
                        if transport {
                            5
                        } else {
                            online_delay
                        }
                    }
                };
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_secs(next_delay)) => {}
                    () = wake.notified() => {}
                }
            }
        })
        .abort_handle()
    }

    /// Subscribe to the caller's `user_conversations` RTDB node so unread changes
    /// surface in real time (API v0.8.4 § Reading in real time). The event is used
    /// only as a "something changed" poke that triggers an accurate REST count —
    /// so an unknown RTDB payload schema can't corrupt the badge, and if the
    /// subscription fails the periodic poll still keeps it current.
    fn spawn_cmail_conversations_stream(&self) -> tokio::task::AbortHandle {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        tokio::spawn(cmail_conversations_stream_loop(client, tx)).abort_handle()
    }

    fn spawn_cmail_unread_poller(&self) -> tokio::task::AbortHandle {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        let wake = self.cmail_notify.clone();
        let online_delay = crate::config::get().cmail_refresh_secs;
        tokio::spawn(async move {
            // Same shape as the notifications badge poller: it runs globally so
            // new private mail is discoverable while the user is elsewhere.
            tokio::time::sleep(Duration::from_secs(3)).await;
            loop {
                let next_delay = match client.list_cmail_conversations().await {
                    Ok(conversations) => {
                        let (count, latest_from) = cmail_unread_summary(&conversations);
                        if tx
                            .send(BgEvent::CmailUnread { count, latest_from })
                            .is_err()
                        {
                            return;
                        }
                        online_delay
                    }
                    Err(e) => {
                        let transport = e.is_transport();
                        let msg = note_api_err(&tx, e);
                        tracing::debug!(error = %msg, "cmail unread poll failed");
                        if transport {
                            5
                        } else {
                            online_delay
                        }
                    }
                };
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_secs(next_delay)) => {}
                    () = wake.notified() => {}
                }
            }
        })
        .abort_handle()
    }

    /// A slow background poll of the feed head. While the user is viewing the
    /// feed, it fetches the newest page and the UI prepends genuinely-new
    /// entries without moving the scroll position (see
    /// [`FeedScreen::apply_new_head`]). Gated by `feed_active` so it never
    /// fetches off-screen; the interval comes from config (`feed_refresh_secs`).
    /// One long-lived task, like the unread poller. Errors are funnelled through
    /// `note_api_err` for the connectivity side-channel but otherwise stay
    /// silent — a background poll must never nag the user.
    fn spawn_feed_head_poller(&self) -> tokio::task::AbortHandle {
        let client = self.client.clone();
        let tx = self.bg_tx.clone();
        let active = self.feed_active.clone();
        let interval = crate::config::get().feed_refresh_secs;
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(interval)).await;
                if !active.load(Ordering::Relaxed) {
                    continue; // not viewing the feed — don't fetch
                }
                match client.list_entries(None, None).await {
                    Ok((entries, _cursor)) => {
                        if tx.send(BgEvent::FeedHead(entries)).is_err() {
                            return; // app gone
                        }
                    }
                    Err(e) => {
                        let msg = note_api_err(&tx, e);
                        tracing::debug!(error = %msg, "feed head poll failed");
                    }
                }
            }
        })
        .abort_handle()
    }
}

/// Resolves when the process is asked to end from outside.
#[cfg(unix)]
async fn terminated() {
    use tokio::signal::unix::{signal, SignalKind};
    let (Ok(mut term), Ok(mut hangup)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::hangup()),
    ) else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = hangup.recv() => {}
    }
}

#[cfg(not(unix))]
async fn terminated() {
    std::future::pending().await
}

/// Collapse runs of same-direction mouse-wheel events within one input burst,
/// keeping the first of each run. Some terminals/compositors emit several wheel
/// events per physical notch (high-resolution scrolling); without this, one
/// notch would move the selection by several rows. Distinct notches arrive in
/// separate bursts and so still register one move each. Non-scroll events pass
/// through unchanged and break a run.
fn coalesce_scroll(batch: Vec<Event>) -> Vec<Event> {
    let mut out = Vec::with_capacity(batch.len());
    let mut prev_scroll: Option<event::MouseEventKind> = None;
    for ev in batch {
        let scroll_kind = match &ev {
            Event::Mouse(m)
                if matches!(
                    m.kind,
                    event::MouseEventKind::ScrollDown | event::MouseEventKind::ScrollUp
                ) =>
            {
                Some(m.kind)
            }
            _ => None,
        };
        if scroll_kind.is_some() && scroll_kind == prev_scroll {
            continue; // repeat from the same physical notch — drop it
        }
        prev_scroll = scroll_kind;
        out.push(ev);
    }
    out
}

/// Build a synthetic key-press event (used to translate mouse-wheel scrolls into
/// the same one-step navigation as the arrow keys).
fn synthetic_key(code: KeyCode) -> event::KeyEvent {
    event::KeyEvent::new(code, KeyModifiers::empty())
}

/// Block on a future from within the App run-loop task. Safe here because
/// `Client::tokens()` only reads a `RwLock` — it does not itself await on
/// anything that would re-enter the runtime.
fn block_on<F: std::future::Future>(f: F) -> F::Output {
    tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(f))
}

/// Classify a background `ApiError`, emit the matching [`ApiSignal`] to the main
/// loop, and flatten the error to its display string for the per-screen path.
/// This replaces the bare `.map_err(|e| note_api_err(&tx, e))` at every authenticated
/// API spawn site, so connectivity/auth conditions reach the central funnel
/// without disturbing any screen's `Result<_, String>` handling.
fn note_api_err(tx: &BgSender, e: ApiError) -> String {
    let signal = if e.is_transport() {
        ApiSignal::Offline
    } else if e.is_rate_limited() {
        ApiSignal::RateLimited {
            retry_after_secs: e.retry_after_secs().unwrap_or(5),
        }
    } else if let Some(status) = e.account_status() {
        // Banned, deleted or deletion-pending: no call will succeed, whatever
        // this one was, so it ends the session with its reason.
        ApiSignal::AccountRefused(status)
    } else if matches!(
        e,
        ApiError::Api {
            code: ErrorCode::EmailNotVerified,
            ..
        }
    ) {
        // A 403 that any authenticated call can answer with (§ Access). The
        // session is fine, so this rides its own signal rather than the
        // session-expiry one.
        ApiSignal::EmailNotVerified
    } else if e.is_unauthorized() {
        // Any 401 that reaches us has already outlived the client's
        // refresh-once, so the session is genuinely dead.
        ApiSignal::SessionExpired
    } else {
        // A server-origin error (404, validation, …) still proves we're online.
        ApiSignal::Online
    };
    let _ = tx.send(BgEvent::ApiSignal(signal));
    e.user_message()
}

/// Periodically re-read the open C-Mail conversation over REST and merge the
/// newest window in (`apply_live` de-dupes) — the reliable refresh path even
/// when the SSE stream doesn't deliver. Stops when its generation is superseded.
async fn cmail_conversation_poll_loop(
    client: Client,
    tx: BgSender,
    conversation_id: String,
    epoch: u64,
    epoch_ref: Arc<AtomicU64>,
    live_ms: Arc<AtomicI64>,
) {
    // Paced off whether the stream is carrying, exactly as cIRC is: snappy for
    // a DM when the poll is the delivery mechanism, nearly free when it is a
    // safety net. Was a flat 4s, which assumed the stream never worked; since
    // the SSE total-deadline fix it usually does.
    loop {
        tokio::time::sleep(circ_poll_interval(
            live_ms.load(Ordering::Relaxed),
            now_millis(),
        ))
        .await;
        if epoch != epoch_ref.load(Ordering::SeqCst) {
            return;
        }
        match client
            .read_cmail_conversation(&conversation_id, None, None)
            .await
        {
            Ok((messages, _cursor)) => {
                if epoch != epoch_ref.load(Ordering::SeqCst) {
                    return;
                }
                if !messages.is_empty()
                    && tx
                        .send(BgEvent::CmailLive {
                            conversation_id: conversation_id.clone(),
                            epoch,
                            updates: messages.into_iter().map(CmailMessageUpdate::Full).collect(),
                        })
                        .is_err()
                {
                    return;
                }
            }
            Err(e) => {
                tracing::debug!(error = %e, conversation_id, "cmail conversation poll failed");
            }
        }
    }
}

/// The lifetime of one live RTDB C-Mail stream. Holds the SSE connection open,
/// forwards parsed messages tagged with `epoch`, and stops as soon as its
/// generation is superseded (the user opened another conversation or left).
///
/// A dropped connection is reopened after a growing pause and a token refresh,
/// at most [`MAX_RECONNECT_ATTEMPTS`] times in a row, never in a tight loop
/// (§ "don't reconnect in a loop"). Past that the REST poll carries the thread.
async fn cmail_stream_loop(
    client: Client,
    tx: BgSender,
    conversation_id: String,
    epoch: u64,
    epoch_ref: Arc<AtomicU64>,
    live_ms: Arc<AtomicI64>,
) {
    // A JSON-string value for `orderBy`, percent-encoded, plus a bounded window —
    // both required by the RTDB security rules (v0.8.4 § Reading in real time).
    let params: [(&str, &str); 2] = [("orderBy", "%22timestamp%22"), ("limitToLast", "50")];
    let path = format!("/dm_messages/{conversation_id}");
    let superseded = |epoch_ref: &Arc<AtomicU64>| epoch != epoch_ref.load(Ordering::SeqCst);
    // ~1h token life, so this comfortably covers a long session while bounding a
    // pathological refresh/revoke loop.
    let mut reconnects: u32 = 0;

    loop {
        if superseded(&epoch_ref) {
            return;
        }
        let tokens = client.tokens().await;
        if tokens.rtdb_url.is_empty() || tokens.id_token.is_empty() {
            return;
        }
        let rtdb = match RtdbClient::new(tokens.rtdb_url, tokens.id_token) {
            Ok(c) => c,
            Err(e) => {
                // Building fails only when the HTTP/TLS stack cannot start,
                // which no retry changes, so this ends here as cIRC's does.
                tracing::debug!(error = %e, "cmail rtdb client build failed; live updates off");
                return;
            }
        };
        let mut rx = match rtdb.subscribe(&path, &params).await {
            Ok(rx) => rx,
            Err(e) => {
                // A refused subscribe is an attempt, not the end. Only
                // `circ_stream_loop` learned this; the rest returned, so one
                // refusal ended live updates for the cmail message stream until the
                // reader navigated away and back.
                tracing::debug!(error = %e, "cmail rtdb subscribe failed; live updates off; reconnecting");
                if superseded(&epoch_ref) {
                    return;
                }
                reconnects += 1;
                if reconnects > MAX_RECONNECT_ATTEMPTS {
                    return;
                }
                tokio::time::sleep(reconnect_delay(reconnects)).await;
                let _ = client.refresh().await;
                continue;
            }
        };

        let mut token_expired = false;
        while let Some(ev) = rx.recv().await {
            // The failure budget starts over once the stream delivers, which
            // is what proves it carries (RTDB opens every subscription with a
            // `put` of the current value). Six *consecutive* failures is the
            // meaning: counting lifetime drops let an hourly token refresh end
            // live updates in a long session, and resetting as soon as the
            // subscribe call returned let a stream that opened and closed at
            // once retry every second forever, never climbing the ladder.
            if ev.is_ok() {
                reconnects = 0;
            }
            if superseded(&epoch_ref) {
                return;
            }
            // Anything at all, keepalives included, proves the stream carries;
            // a quiet conversation would otherwise look like a dead one.
            if ev.is_ok() {
                live_ms.store(now_millis(), Ordering::Relaxed);
            }
            match ev {
                Ok(SseEvent {
                    kind: kind @ (SseEventKind::Put | SseEventKind::Patch),
                    data,
                }) => {
                    let path_str = data.get("path").and_then(|p| p.as_str()).unwrap_or("/");
                    let payload = data.get("data").unwrap_or(&serde_json::Value::Null);
                    // Patches too: since v0.9.8 a delete can arrive as one.
                    let updates = cmail_message_updates_from_rtdb_event(kind, path_str, payload);
                    if !updates.is_empty()
                        && tx
                            .send(BgEvent::CmailLive {
                                conversation_id: conversation_id.clone(),
                                epoch,
                                updates,
                            })
                            .is_err()
                    {
                        return; // App is shutting down.
                    }
                }
                Ok(SseEvent {
                    kind: SseEventKind::AuthRevoked,
                    ..
                }) => {
                    token_expired = true;
                    break;
                }
                // `cancel` means the rules denied the path — retrying won't help.
                Ok(SseEvent {
                    kind: SseEventKind::Cancel,
                    ..
                }) => return,
                Ok(SseEvent {
                    kind: SseEventKind::KeepAlive,
                    ..
                }) => {}
                Err(e) => {
                    // A transport error ends this connection, not the
                    // subscription: back to the ladder, as cIRC does. This used
                    // to `return`, so one blip ended live updates for the open
                    // conversation until the reader left it and came back.
                    tracing::debug!(error = %e, "cmail rtdb stream error; reconnecting");
                    break;
                }
            }
        }

        if superseded(&epoch_ref) {
            return;
        }
        // `token_expired` no longer gates the retry: a plain transport drop is
        // just as worth reconnecting, and giving up on one meant live updates
        // stopped for the rest of the conversation.
        let _ = token_expired;
        reconnects += 1;
        if reconnects > MAX_RECONNECT_ATTEMPTS {
            return;
        }
        tokio::time::sleep(reconnect_delay(reconnects)).await;
        let _ = client.refresh().await;
    }
}

/// Live RTDB stream for a cIRC room (`chat_messages/<roomId>`). Same lifecycle as
/// [`cmail_stream_loop`]: epoch-guarded, conservative token-expiry-only reconnect.
/// Periodically re-read an open cIRC room over REST and merge the newest window
/// into the view (`apply_live` de-dupes). This is the reliable refresh path for
/// the room — it works even when the SSE stream doesn't — at a fast cadence
/// suited to chat. Stops when its stream generation is superseded (room left).
/// Poll cadence when the stream is not demonstrably carrying: fast enough that
/// the room reads as instant messaging with no stream at all.
const FAST_POLL_SECS: u64 = 3;

/// One pass of the update check, as the event to send, if any.
///
/// The stamp is written BEFORE the request so an offline or rate-limited run
/// waits out the interval like any other, instead of retrying on every launch.
///
/// Every prefs read and write for the update check lives here, so the event
/// handler stays a pure function of the message it receives.
async fn update_check_once() -> Option<BgEvent> {
    let now = now_millis() / 1_000;
    let prefs = crate::prefs::Prefs::load();
    let seen = prefs.last_seen_version.clone();
    if !prefs.update_check_due(now) {
        // Not due, but a release found on an earlier run may still be newer
        // than this binary, and the badge and menu entry are where the user
        // goes for it. Offer it without announcing it again.
        let release = crate::update::remembered(seen.as_deref(), crate::update::current_version())?;
        return Some(BgEvent::UpdateAvailable {
            release,
            announce: false,
        });
    }
    crate::prefs::Prefs::edit(|p| p.last_update_check = Some(now));

    let release = crate::update::check(crate::update::current_version()).await?;
    // Mention a given version once, however many times cs-tui is started
    // while it is the newest. The badge and menu entry carry it from then on,
    // so nothing is lost by staying quiet.
    // Announce only if the "already told them" marker actually lands. If prefs
    // cannot be written, a toast every launch is worse than no toast: the badge
    // still carries the release, so nothing is lost, and the user is not
    // nagged forever by a fault they cannot see.
    let announce = seen.as_deref() != Some(release.version.as_str()) && {
        let version = release.version.clone();
        crate::prefs::Prefs::edit(|p| p.last_seen_version = Some(version))
    };
    Some(BgEvent::UpdateAvailable { release, announce })
}

/// How long the cIRC REST poll waits, given when the stream was last heard from.
///
/// The cadence is earned, not assumed. While the stream is proving itself (an
/// event, a keepalive, anything inside the trust window) the poll is a genuine
/// safety net and can be slow. Before that, and any time the stream goes quiet,
/// the poll *is* the delivery mechanism and has to be fast enough for a chat
/// room.
///
/// A flat slow poll was the first attempt and it was wrong: it assumed the SSE
/// timeout fix works against the live server, which is verified locally but not
/// end to end. If that assumption were ever false, a flat slow poll would turn a
/// three second worst case into a forty five second one. Pacing off observed
/// liveness removes the assumption rather than betting on it, and self-corrects
/// within one trust window if the stream dies mid-session.
///
/// `last_live_ms` of `0` means nothing has been heard yet, which is the state a
/// freshly opened room starts in.
fn circ_poll_interval(last_live_ms: i64, now_ms: i64) -> Duration {
    const FAST_SECS: u64 = FAST_POLL_SECS;
    /// Roughly 1.3 reads a minute against the 45/min cap.
    const SLOW_SECS: u64 = 45;
    /// Comfortably longer than Firebase's keepalive spacing, so an ordinary gap
    /// between keepalives never trips the poll back into fast mode.
    const TRUST_WINDOW_MS: i64 = 90_000;

    let trusted = last_live_ms > 0 && now_ms.saturating_sub(last_live_ms) < TRUST_WINDOW_MS;
    Duration::from_secs(if trusted { SLOW_SECS } else { FAST_SECS })
}

async fn circ_room_poll_loop(
    client: Client,
    tx: BgSender,
    room_id: String,
    epoch: u64,
    epoch_ref: Arc<AtomicU64>,
    live_ms: Arc<AtomicI64>,
) {
    let interval = |live_ms: &Arc<AtomicI64>| {
        circ_poll_interval(live_ms.load(Ordering::Relaxed), now_millis())
    };
    // Whether the poll last ran as a safety net or as the delivery mechanism.
    // Logged only when it changes, so a debug run shows exactly when the live
    // stream started or stopped carrying without a line every few seconds.
    // This is the signal that answers "is SSE actually delivering", which
    // cannot be settled from the tests alone.
    let mut was_trusted: Option<bool> = None;
    loop {
        let wait = interval(&live_ms);
        let trusted = wait.as_secs() > FAST_POLL_SECS;
        if was_trusted != Some(trusted) {
            was_trusted = Some(trusted);
            if trusted {
                tracing::debug!(room_id, "circ live stream is carrying; poll backing off");
            } else {
                tracing::debug!(room_id, "circ poll is the delivery mechanism; stream quiet");
            }
        }
        tokio::time::sleep(wait).await;
        if epoch != epoch_ref.load(Ordering::SeqCst) {
            return;
        }
        match client.read_circ_room(&room_id, None, None).await {
            Ok((messages, _cursor)) => {
                if epoch != epoch_ref.load(Ordering::SeqCst) {
                    return;
                }
                // A REST page is always whole messages, so every row is a
                // `Full` update; only the live stream carries patches.
                let updates: Vec<CircMessageUpdate> =
                    messages.into_iter().map(CircMessageUpdate::Full).collect();
                if !updates.is_empty()
                    && tx
                        .send(BgEvent::CircLive {
                            room_id: room_id.clone(),
                            epoch,
                            updates,
                        })
                        .is_err()
                {
                    return;
                }
            }
            Err(e) => {
                tracing::debug!(error = %e, room_id, "circ room poll failed");
            }
        }
    }
}

/// Periodic REST re-read of the room's user list.
///
/// The roster's live source is the presence SSE node, but that stream ends
/// permanently on any transport error and cannot be established at all on some
/// networks. Without this, entries simply age past `staleAfterMs` and the pane
/// then states, with confidence, that an occupied room is empty, for the rest of
/// the session. The message pane has had exactly this fallback all along; the
/// roster shipped without it.
///
/// Keeps looping on error, like the message poll, since a failed read is
/// precisely when the next one matters.
async fn circ_room_users_poll_loop(
    client: Client,
    tx: BgSender,
    room_id: String,
    epoch: u64,
    epoch_ref: Arc<AtomicU64>,
) {
    // Comfortably inside the server's default 180s staleness window, and 2/min
    // against a 60/min read budget (§ Who's in a room).
    const POLL_SECS: u64 = 30;
    loop {
        tokio::time::sleep(Duration::from_secs(POLL_SECS)).await;
        if epoch != epoch_ref.load(Ordering::SeqCst) {
            return;
        }
        match client.list_circ_room_users(&room_id).await {
            Ok(users) => {
                if epoch != epoch_ref.load(Ordering::SeqCst) {
                    return;
                }
                if tx
                    .send(BgEvent::CircRoomUsers {
                        room_id: room_id.clone(),
                        epoch,
                        result: Ok(users),
                    })
                    .is_err()
                {
                    return;
                }
            }
            Err(e) => {
                // Deliberately not surfaced: the roster is a nicety, and the
                // snapshot already on screen is better than an error banner.
                tracing::debug!(error = %e, room_id, "circ room users poll failed");
            }
        }
    }
}

/// How many times a dropped live stream is re-established before giving up.
///
/// Exported so the room header can say "3/6" rather than just "reconnecting".
pub const MAX_RECONNECT_ATTEMPTS: u32 = 6;

/// How many image downloads may be in flight from one driver call.
///
/// Each is a detached task holding an HTTPS connection. A room or feed full of
/// pictures used to start all of them at once; the remainder are picked up by
/// the next call, which happens whenever anything new arrives.
const MAX_IMAGE_FETCHES_AT_ONCE: usize = 4;

/// Backoff before reconnect attempt `n` (1-based).
///
/// Ramps and then holds at fifteen seconds, so a brief blip recovers almost
/// immediately while a real outage is not hammered. Six attempts spans roughly
/// half a minute of backoff plus however long each attempt itself takes.
fn reconnect_delay(attempt: u32) -> Duration {
    const LADDER: [u64; 5] = [1, 2, 4, 8, 15];
    let idx = (attempt.max(1) as usize - 1).min(LADDER.len() - 1);
    Duration::from_secs(LADDER[idx])
}

async fn circ_stream_loop(
    client: Client,
    tx: BgSender,
    room_id: String,
    epoch: u64,
    epoch_ref: Arc<AtomicU64>,
    live_ms: Arc<AtomicI64>,
) {
    let params: [(&str, &str); 2] = [("orderBy", "%22timestamp%22"), ("limitToLast", "50")];
    let path = circ_messages_path(&room_id);
    let superseded = |epoch_ref: &Arc<AtomicU64>| epoch != epoch_ref.load(Ordering::SeqCst);
    let mut reconnects: u32 = 0;

    loop {
        if superseded(&epoch_ref) {
            return;
        }
        let tokens = client.tokens().await;
        if tokens.rtdb_url.is_empty() || tokens.id_token.is_empty() {
            return;
        }
        let rtdb = match RtdbClient::new(tokens.rtdb_url, tokens.id_token) {
            Ok(c) => c,
            Err(e) => {
                tracing::debug!(error = %e, "circ rtdb client build failed; live updates off");
                return;
            }
        };
        let mut rx = match rtdb.subscribe(&path, &params).await {
            Ok(rx) => rx,
            Err(e) => {
                // A failed reconnect is still a reconnect attempt, so fall
                // through to the ladder instead of ending the subscription on
                // the first refusal.
                tracing::debug!(error = %e, "circ rtdb subscribe failed; reconnecting");
                if superseded(&epoch_ref) {
                    return;
                }
                reconnects += 1;
                if reconnects > MAX_RECONNECT_ATTEMPTS {
                    let _ = tx.send(BgEvent::CircStreamState {
                        room_id: room_id.clone(),
                        epoch,
                        state: CircStreamState::Lost,
                    });
                    return;
                }
                let _ = tx.send(BgEvent::CircStreamState {
                    room_id: room_id.clone(),
                    epoch,
                    state: CircStreamState::Reconnecting(reconnects),
                });
                tokio::time::sleep(reconnect_delay(reconnects)).await;
                let _ = client.refresh().await;
                continue;
            }
        };

        // Back on the air. Sent unconditionally rather than only after a
        // reconnect: it is idempotent, and it means the header cannot get stuck
        // showing a stale "reconnecting" if an attempt succeeds.
        if reconnects > 0
            && tx
                .send(BgEvent::CircStreamState {
                    room_id: room_id.clone(),
                    epoch,
                    state: CircStreamState::Live,
                })
                .is_err()
        {
            return;
        }

        let mut token_expired = false;
        while let Some(ev) = rx.recv().await {
            // The failure budget starts over once the stream delivers, which
            // is what proves it carries (RTDB opens every subscription with a
            // `put` of the current value). Six *consecutive* failures is the
            // meaning: counting lifetime drops let an hourly token refresh end
            // live updates in a long session, and resetting as soon as the
            // subscribe call returned let a stream that opened and closed at
            // once retry every second forever, never climbing the ladder.
            if ev.is_ok() {
                reconnects = 0;
            }
            if superseded(&epoch_ref) {
                return;
            }
            // Anything at all, keepalives included, proves the stream is
            // carrying. Keepalives matter most: a quiet room produces no
            // messages, and without counting them an idle room would look
            // indistinguishable from a dead stream.
            if ev.is_ok() {
                live_ms.store(now_millis(), Ordering::Relaxed);
            }
            match ev {
                Ok(SseEvent {
                    kind: kind @ (SseEventKind::Put | SseEventKind::Patch),
                    data,
                }) => {
                    let path_str = data.get("path").and_then(|p| p.as_str()).unwrap_or("/");
                    let payload = data.get("data").unwrap_or(&serde_json::Value::Null);
                    // The kind has to travel: a v0.8.4 deletion arrives as a
                    // patch on a message we already hold, and decoding it as a
                    // whole message would blank the row it lands on.
                    let updates = circ_message_updates_from_rtdb_event(kind, path_str, payload);
                    if !updates.is_empty()
                        && tx
                            .send(BgEvent::CircLive {
                                room_id: room_id.clone(),
                                epoch,
                                updates,
                            })
                            .is_err()
                    {
                        return;
                    }
                }
                Ok(SseEvent {
                    kind: SseEventKind::AuthRevoked,
                    ..
                }) => {
                    token_expired = true;
                    break;
                }
                Ok(SseEvent {
                    kind: SseEventKind::Cancel,
                    ..
                }) => return,
                Ok(SseEvent {
                    kind: SseEventKind::KeepAlive,
                    ..
                }) => {}
                Err(e) => {
                    // Any transport error ends this connection but not the
                    // subscription: fall through to the ladder rather than
                    // giving up. This used to `return`, which meant a single
                    // blip took live updates out for the rest of the session.
                    tracing::debug!(error = %e, "circ rtdb stream error; reconnecting");
                    break;
                }
            }
        }

        if superseded(&epoch_ref) {
            return;
        }
        // Every close is retryable except an explicit `cancel` (handled above by
        // returning): EOF, a transport error and `auth_revoked` all mean the
        // same thing to a reader, which is that the room stopped being live.
        reconnects += 1;
        if reconnects > MAX_RECONNECT_ATTEMPTS {
            let _ = tx.send(BgEvent::CircStreamState {
                room_id: room_id.clone(),
                epoch,
                state: CircStreamState::Lost,
            });
            return;
        }
        if tx
            .send(BgEvent::CircStreamState {
                room_id: room_id.clone(),
                epoch,
                state: CircStreamState::Reconnecting(reconnects),
            })
            .is_err()
        {
            return;
        }
        tokio::time::sleep(reconnect_delay(reconnects)).await;
        // Refresh unconditionally: the token is the one cause we can actually
        // fix, and a refresh that was not needed is cheap.
        if client.refresh().await.is_err() && token_expired {
            let _ = tx.send(BgEvent::CircStreamState {
                room_id: room_id.clone(),
                epoch,
                state: CircStreamState::Lost,
            });
            return;
        }
    }
}

/// Live RTDB stream for a cIRC room's user list (`chat_presence/<roomId>`,
/// § Reading a room in real time). Same lifecycle as [`circ_stream_loop`]:
/// epoch-guarded, conservative token-expiry-only reconnect.
///
/// The node holds one small entry per person in the room, so it is subscribed
/// without query parameters. It is read-only: our own presence is published
/// through `POST /v1/circ/:roomId/presence`, never through an RTDB write.
async fn circ_presence_stream_loop(
    client: Client,
    tx: BgSender,
    room_id: String,
    epoch: u64,
    epoch_ref: Arc<AtomicU64>,
) {
    let path = circ_presence_path(&room_id);
    let superseded = |epoch_ref: &Arc<AtomicU64>| epoch != epoch_ref.load(Ordering::SeqCst);
    let mut reconnects: u32 = 0;

    loop {
        if superseded(&epoch_ref) {
            return;
        }
        let tokens = client.tokens().await;
        if tokens.rtdb_url.is_empty() || tokens.id_token.is_empty() {
            return;
        }
        let rtdb = match RtdbClient::new(tokens.rtdb_url, tokens.id_token) {
            Ok(c) => c,
            Err(e) => {
                tracing::debug!(error = %e, "circ presence rtdb client build failed");
                return;
            }
        };
        let mut rx = match rtdb.subscribe(&path, &[]).await {
            Ok(rx) => rx,
            Err(e) => {
                // A refused subscribe is an attempt, not the end. Only
                // `circ_stream_loop` learned this; the rest returned, so one
                // refusal ended live updates for the circ presence stream until the
                // reader navigated away and back.
                tracing::debug!(error = %e, "circ presence subscribe failed; roster falls back to the REST poll; reconnecting");
                if superseded(&epoch_ref) {
                    return;
                }
                reconnects += 1;
                if reconnects > MAX_RECONNECT_ATTEMPTS {
                    return;
                }
                tokio::time::sleep(reconnect_delay(reconnects)).await;
                let _ = client.refresh().await;
                continue;
            }
        };

        let mut token_expired = false;
        while let Some(ev) = rx.recv().await {
            // The failure budget starts over once the stream delivers, which
            // is what proves it carries (RTDB opens every subscription with a
            // `put` of the current value). Six *consecutive* failures is the
            // meaning: counting lifetime drops let an hourly token refresh end
            // live updates in a long session, and resetting as soon as the
            // subscribe call returned let a stream that opened and closed at
            // once retry every second forever, never climbing the ladder.
            if ev.is_ok() {
                reconnects = 0;
            }
            if superseded(&epoch_ref) {
                return;
            }
            match ev {
                Ok(SseEvent {
                    kind: kind @ (SseEventKind::Put | SseEventKind::Patch),
                    data,
                }) => {
                    let path_str = data.get("path").and_then(|p| p.as_str()).unwrap_or("/");
                    let payload = data.get("data").unwrap_or(&serde_json::Value::Null);
                    let updates = circ_presence_updates_from_rtdb_event(kind, path_str, payload);
                    if !updates.is_empty()
                        && tx
                            .send(BgEvent::CircPresenceLive {
                                room_id: room_id.clone(),
                                epoch,
                                updates,
                            })
                            .is_err()
                    {
                        return;
                    }
                }
                Ok(SseEvent {
                    kind: SseEventKind::AuthRevoked,
                    ..
                }) => {
                    token_expired = true;
                    break;
                }
                Ok(SseEvent {
                    kind: SseEventKind::Cancel,
                    ..
                }) => return,
                Ok(SseEvent {
                    kind: SseEventKind::KeepAlive,
                    ..
                }) => {}
                Err(e) => {
                    // Retryable, same as the message stream. Tracked on this
                    // loop's own counter: the two drop and recover
                    // independently, so one shared counter would let a healthy
                    // stream's success reset a failing stream's backoff.
                    tracing::debug!(error = %e, "circ presence stream error; reconnecting");
                    break;
                }
            }
        }

        if superseded(&epoch_ref) {
            return;
        }
        // `token_expired` no longer gates the retry: a plain transport drop is
        // just as worth reconnecting, and the roster going quietly stale was the
        // whole complaint. Kept only so the terminal-event arm still has
        // somewhere to record what it saw.
        let _ = token_expired;
        reconnects += 1;
        if reconnects > MAX_RECONNECT_ATTEMPTS {
            return;
        }
        tokio::time::sleep(reconnect_delay(reconnects)).await;
        // Deliberately no header indicator for this one: the roster is
        // supplementary, it has its own 30s REST fallback, and a second banner
        // would crowd the one that matters.
        let _ = client.refresh().await;
    }
}

/// Announce that the user is in `room_id`, then keep announcing for as long as
/// the room is open (§ Announce Your Presence).
///
/// The cadence is read off each response rather than hard-coded, exactly as the
/// spec asks, and every beat carries the user's last keystroke so they show as
/// idle rather than dropping out of the list. A keystroke also wakes the loop
/// for the extra beat the spec asks for on waking up, throttled by
/// [`CIRC_PRESENCE_MIN_GAP`] so a fast typist cannot spend the room's budget.
/// Epoch-guarded like the streams, so leaving the room stops the heartbeat.
async fn circ_presence_beat_loop(
    client: Client,
    tx: BgSender,
    room_id: String,
    epoch: u64,
    epoch_ref: Arc<AtomicU64>,
    activity_ms: Arc<AtomicI64>,
    activity_notify: Arc<Notify>,
) {
    loop {
        if epoch != epoch_ref.load(Ordering::SeqCst) {
            return;
        }
        let last_activity = activity_ms.load(Ordering::Relaxed);
        let last_activity = (last_activity > 0).then_some(last_activity);
        let sent_at = Instant::now();
        let wait = match client.announce_circ_presence(&room_id, last_activity).await {
            Ok(response) => {
                let interval = response.heartbeat_interval();
                if epoch != epoch_ref.load(Ordering::SeqCst) {
                    return;
                }
                if tx
                    .send(BgEvent::CircPresenceBeat {
                        room_id: room_id.clone(),
                        epoch,
                        response: Box::new(response),
                    })
                    .is_err()
                {
                    return;
                }
                interval
            }
            Err(e) => {
                tracing::debug!(error = %e, room_id, "circ presence heartbeat failed");
                CIRC_PRESENCE_RETRY
            }
        };
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = activity_notify.notified() => {
                // Woken by a keystroke: send the extra beat, but never sooner
                // than the floor, so a burst of typing is still one request.
                let since = sent_at.elapsed();
                if since < CIRC_PRESENCE_MIN_GAP {
                    tokio::time::sleep(CIRC_PRESENCE_MIN_GAP - since).await;
                }
            }
        }
    }
}

/// Live RTDB stream for a C-Mail conversation's typing indicator
/// (`dm_presence/<conversationId>`, § Reading in real time). Same lifecycle as
/// the message stream it rides alongside, and it shares that stream's
/// generation so leaving the thread drops late events.
async fn cmail_presence_stream_loop(
    client: Client,
    tx: BgSender,
    conversation_id: String,
    epoch: u64,
    epoch_ref: Arc<AtomicU64>,
) {
    let path = cmail_presence_path(&conversation_id);
    let superseded = |epoch_ref: &Arc<AtomicU64>| epoch != epoch_ref.load(Ordering::SeqCst);
    let mut reconnects: u32 = 0;

    loop {
        if superseded(&epoch_ref) {
            return;
        }
        let tokens = client.tokens().await;
        if tokens.rtdb_url.is_empty() || tokens.id_token.is_empty() {
            return;
        }
        let rtdb = match RtdbClient::new(tokens.rtdb_url, tokens.id_token) {
            Ok(c) => c,
            Err(e) => {
                // Building fails only when the HTTP/TLS stack cannot start,
                // which no retry changes, so this ends here as cIRC's does.
                tracing::debug!(error = %e, "cmail presence rtdb client build failed; live updates off");
                return;
            }
        };
        let mut rx = match rtdb.subscribe(&path, &[]).await {
            Ok(rx) => rx,
            Err(e) => {
                // A refused subscribe is an attempt, not the end. Only
                // `circ_stream_loop` learned this; the rest returned, so one
                // refusal ended live updates for the cmail presence stream until the
                // reader navigated away and back.
                tracing::debug!(error = %e, "cmail presence subscribe failed; indicator off; reconnecting");
                if superseded(&epoch_ref) {
                    return;
                }
                reconnects += 1;
                if reconnects > MAX_RECONNECT_ATTEMPTS {
                    return;
                }
                tokio::time::sleep(reconnect_delay(reconnects)).await;
                let _ = client.refresh().await;
                continue;
            }
        };

        let mut token_expired = false;
        while let Some(ev) = rx.recv().await {
            // The failure budget starts over once the stream delivers, which
            // is what proves it carries (RTDB opens every subscription with a
            // `put` of the current value). Six *consecutive* failures is the
            // meaning: counting lifetime drops let an hourly token refresh end
            // live updates in a long session, and resetting as soon as the
            // subscribe call returned let a stream that opened and closed at
            // once retry every second forever, never climbing the ladder.
            if ev.is_ok() {
                reconnects = 0;
            }
            if superseded(&epoch_ref) {
                return;
            }
            match ev {
                Ok(SseEvent {
                    kind: kind @ (SseEventKind::Put | SseEventKind::Patch),
                    data,
                }) => {
                    let path_str = data.get("path").and_then(|p| p.as_str()).unwrap_or("/");
                    let payload = data.get("data").unwrap_or(&serde_json::Value::Null);
                    let updates = cmail_presence_updates_from_rtdb_event(kind, path_str, payload);
                    if !updates.is_empty()
                        && tx
                            .send(BgEvent::CmailTypingLive {
                                conversation_id: conversation_id.clone(),
                                epoch,
                                updates,
                            })
                            .is_err()
                    {
                        return;
                    }
                }
                Ok(SseEvent {
                    kind: SseEventKind::AuthRevoked,
                    ..
                }) => {
                    token_expired = true;
                    break;
                }
                Ok(SseEvent {
                    kind: SseEventKind::Cancel,
                    ..
                }) => return,
                Ok(SseEvent {
                    kind: SseEventKind::KeepAlive,
                    ..
                }) => {}
                Err(e) => {
                    // Retryable for the same reason as the message stream.
                    tracing::debug!(error = %e, "cmail presence stream error; reconnecting");
                    break;
                }
            }
        }

        if superseded(&epoch_ref) {
            return;
        }
        // `token_expired` no longer gates the retry: a plain transport drop is
        // just as worth reconnecting, and giving up on one meant live updates
        // stopped for the rest of the conversation.
        let _ = token_expired;
        reconnects += 1;
        if reconnects > MAX_RECONNECT_ATTEMPTS {
            return;
        }
        tokio::time::sleep(reconnect_delay(reconnects)).await;
        let _ = client.refresh().await;
    }
}

/// Long-lived subscription to `user_conversations/<uid>`: each change pokes an
/// accurate REST unread refresh (so the badge/toast are real-time without parsing
/// the RTDB payload). Errors terminate the stream, leaving the periodic poll as
/// the correctness fallback, and only a token expiry reconnects (bounded, no loop).
async fn cmail_conversations_stream_loop(client: Client, tx: BgSender) {
    tokio::time::sleep(Duration::from_secs(3)).await;
    let mut reconnects: u32 = 0;

    loop {
        let tokens = client.tokens().await;
        if tokens.rtdb_url.is_empty() || tokens.id_token.is_empty() {
            return;
        }
        let uid = match cs_api::rtdb::uid_from_jwt(&tokens.id_token) {
            Ok(uid) => uid,
            Err(e) => {
                tracing::debug!(error = %e, "cmail: can't read uid from id_token; badge stays on poll");
                return;
            }
        };
        let rtdb = match RtdbClient::new(tokens.rtdb_url, tokens.id_token) {
            Ok(c) => c,
            Err(e) => {
                tracing::debug!(error = %e, "cmail conversations rtdb client build failed");
                return;
            }
        };
        // The per-user node is small, so an unbounded subscribe is cheap; if the
        // rules reject it the badge simply stays on the poll.
        let path = format!("/user_conversations/{uid}");
        let mut rx = match rtdb.subscribe(&path, &[]).await {
            Ok(rx) => rx,
            Err(e) => {
                // This loop is spawned once per session and never respawned, so
                // returning here pinned the unread badge to its slow poll for
                // the rest of the session with no recovery path at all.
                tracing::debug!(error = %e, "cmail conversations subscribe failed; reconnecting");
                reconnects += 1;
                if reconnects > MAX_RECONNECT_ATTEMPTS {
                    return;
                }
                tokio::time::sleep(reconnect_delay(reconnects)).await;
                let _ = client.refresh().await;
                continue;
            }
        };

        let mut token_expired = false;
        while let Some(ev) = rx.recv().await {
            // The failure budget starts over once the stream delivers, which
            // is what proves it carries (RTDB opens every subscription with a
            // `put` of the current value). Six *consecutive* failures is the
            // meaning: counting lifetime drops let an hourly token refresh end
            // live updates in a long session, and resetting as soon as the
            // subscribe call returned let a stream that opened and closed at
            // once retry every second forever, never climbing the ladder.
            if ev.is_ok() {
                reconnects = 0;
            }
            match ev {
                Ok(SseEvent {
                    kind: SseEventKind::Put | SseEventKind::Patch,
                    ..
                }) => {
                    // Poke: recompute the authoritative count via REST, then
                    // fold whatever arrived during the pause into at most one
                    // more. Pausing alone only spaced a burst out: every queued
                    // event still cost its own list call afterwards.
                    let drained = loop {
                        if let Ok(conversations) = client.list_cmail_conversations().await {
                            let (count, latest_from) = cmail_unread_summary(&conversations);
                            if tx
                                .send(BgEvent::CmailUnread { count, latest_from })
                                .is_err()
                            {
                                return;
                            }
                        }
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        match drain_pokes(&mut rx) {
                            Drained::Changed => {}
                            other => break other,
                        }
                    };
                    match drained {
                        Drained::Cancelled => return,
                        // The reconnect opens with a `put`, which refreshes.
                        Drained::Closed => break,
                        Drained::Quiet | Drained::Changed => {}
                    }
                }
                Ok(SseEvent {
                    kind: SseEventKind::AuthRevoked,
                    ..
                }) => {
                    token_expired = true;
                    break;
                }
                Ok(SseEvent {
                    kind: SseEventKind::Cancel,
                    ..
                }) => return,
                Ok(SseEvent {
                    kind: SseEventKind::KeepAlive,
                    ..
                }) => {}
                Err(e) => {
                    // Retryable, like the other streams. This one drives the
                    // unread badge; giving up on it left the badge on its slow
                    // poll for the rest of the session.
                    tracing::debug!(error = %e, "cmail conversations stream error; reconnecting");
                    break;
                }
            }
        }

        let _ = token_expired;
        reconnects += 1;
        if reconnects > MAX_RECONNECT_ATTEMPTS {
            return;
        }
        tokio::time::sleep(reconnect_delay(reconnects)).await;
        let _ = client.refresh().await;
    }
}

/// How long live mail waits before the open thread is marked read, so a
/// burst is one `POST /v1/cmail/:id/read` (60/min) and one list refresh.
const CMAIL_READ_DEBOUNCE: Duration = Duration::from_secs(3);

/// What [`drain_pokes`] found queued behind a `user_conversations` change.
#[derive(Debug, PartialEq, Eq)]
enum Drained {
    /// Nothing that needs another refresh.
    Quiet,
    /// More changes: one more refresh covers them all.
    Changed,
    /// The rules refused the path (`cancel`): stop.
    Cancelled,
    /// The connection ended (an error, a revoked token, or the channel closed):
    /// reconnect.
    Closed,
}

/// Take everything already queued on the stream without waiting, so a burst
/// of changes costs one refresh rather than one each.
fn drain_pokes(rx: &mut mpsc::Receiver<Result<SseEvent, cs_api::rtdb::RtdbError>>) -> Drained {
    let mut changed = false;
    loop {
        match rx.try_recv() {
            Ok(Ok(SseEvent {
                kind: SseEventKind::Put | SseEventKind::Patch,
                ..
            })) => changed = true,
            Ok(Ok(SseEvent {
                kind: SseEventKind::KeepAlive,
                ..
            })) => {}
            Ok(Ok(SseEvent {
                kind: SseEventKind::Cancel,
                ..
            })) => return Drained::Cancelled,
            Ok(Ok(SseEvent {
                kind: SseEventKind::AuthRevoked,
                ..
            }))
            | Ok(Err(_))
            | Err(mpsc::error::TryRecvError::Disconnected) => return Drained::Closed,
            Err(mpsc::error::TryRecvError::Empty) => {
                return if changed {
                    Drained::Changed
                } else {
                    Drained::Quiet
                };
            }
        }
    }
}

/// Summarise a C-Mail conversation list for the unread badge and "new mail"
/// toast: the total unread count, plus the username of the most-recently-active
/// unread conversation. The list is ordered unread-first then newest-activity
/// first, so the first unread entry is the freshest sender.
fn cmail_unread_summary(conversations: &[CmailConversation]) -> (u32, Option<String>) {
    let count = conversations.iter().map(|c| c.unread_count).sum();
    let latest_from = conversations
        .iter()
        .find(|c| c.unread_count > 0)
        .map(|c| c.other_user.username.clone());
    (count, latest_from)
}

/// Ring the terminal bell (BEL). Written directly to stdout, out-of-band from the
/// ratatui draw, so it doesn't disturb the screen buffer; write failures (e.g. a
/// closed stdout during shutdown) are ignored.
fn ring_terminal_bell() {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(b"\x07");
    let _ = out.flush();
}

/// Now as milliseconds since the Unix epoch, the shape `lastActivity` takes on
/// the wire (§ Announce Your Presence). A clock before the epoch reports 0,
/// which the heartbeat reads as "never", so it simply omits the field.
fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Whether `content` is one of the mute-family slash commands (§ Commands,
/// "Muting"). They post nothing and change the stored `mutedUsersByRoom`, so
/// the client has to re-read that list to make the change visible. `/muted` is
/// included because its reply is the list itself, and re-reading keeps the view
/// and the answer in step.
fn is_mute_command(content: &str) -> bool {
    let head = content.split_whitespace().next().unwrap_or_default();
    matches!(head, "/mute" | "/unmute" | "/muted" | "/unmuteall")
}

/// What shuffle says while it looks for a first track: which genre, when the
/// config keeps it to one.
fn shuffle_hunting(genre: Option<&str>) -> String {
    match genre {
        Some(genre) => format!("shuffle on · finding {genre} tracks…"),
        None => "shuffle on · finding a jukebox post…".to_string(),
    }
}

/// What a refused reply means (§ Create Reply: "Returns `403` if the entry has
/// `repliesDisabled`"). The screen that offers replying already hides it on
/// such an entry, so this covers the entry that turned replies off while the
/// reply was being written. Account refusals keep the ordinary path.
fn reply_error_text(e: &ApiError) -> Option<String> {
    matches!(
        e,
        ApiError::Api {
            code: ErrorCode::Forbidden,
            ..
        }
    )
    .then(|| "replies are turned off on this post".to_string())
}

/// What a refused login means, for the refusals whose generic wording would
/// mislead on the login screen. `None` for the rest, which take the ordinary
/// path.
///
/// A login refused with `401` is a wrong email or password; the generic
/// wording for a 401, "session expired", is about a session the user does not
/// have yet. An account refusal on login reads differently from one mid-session
/// (see [`cs_api::AccountStatus::login_message`]).
fn login_error_text(e: &ApiError) -> Option<String> {
    if let Some(status) = e.account_status() {
        return Some(status.login_message().to_string());
    }
    if e.is_unauthorized() {
        return Some("Incorrect email or password.".to_string());
    }
    None
}

/// `text` as a sentence: capitalised, with a full stop. For the reasons the
/// login screen shows after a logout, which are written as fragments for
/// toasts.
fn sentence(text: &str) -> String {
    let mut chars = text.trim().chars();
    let mut out: String = match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => return String::new(),
    };
    if !out.ends_with(['.', '!', '?']) {
        out.push('.');
    }
    out
}

/// The line to show for a refused attend (v0.9.8 § Attend), whose `400`,
/// `403`, `404` and `409` each mean something specific. `None` for anything
/// else, which then goes through the ordinary signal path.
///
/// An account refusal is never one of these: it is its own error type, and
/// has to reach the signal path so the session ends with the right reason.
fn attend_error(e: &ApiError) -> Option<String> {
    let ApiError::Api { code, .. } = e else {
        return None;
    };
    match code {
        ErrorCode::Conflict => Some("attendance has closed for this event".to_string()),
        ErrorCode::Forbidden => Some("you can't attend this event".to_string()),
        ErrorCode::ValidationError => Some("this post has no event".to_string()),
        ErrorCode::NotFound => Some("that post is gone".to_string()),
        _ => None,
    }
}

/// The line to show for a refused cIRC delete (§ Delete Your Message), which
/// answers with three different `403`/`404`/`409` conditions that mean three
/// different things. `None` for anything else, so the caller falls back to the
/// generic message.
fn circ_delete_message_error(e: &ApiError) -> Option<String> {
    let ApiError::Api { code, .. } = e else {
        return None;
    };
    match code {
        ErrorCode::Conflict => Some("already deleted".to_string()),
        ErrorCode::Forbidden => Some("that isn't your message".to_string()),
        ErrorCode::NotFound => Some("that message is gone".to_string()),
        _ => None,
    }
}

/// Whether a profile tab has to wait for the profile's user id before it can
/// be fetched: Followers and Following on somebody else's profile, whose
/// endpoint (§ List Followers) reads a missing `userId` as the caller's own.
fn tab_waits_for_user_id(tab: ProfileTab, user_id: Option<&str>, target: &ProfileTarget) -> bool {
    matches!(tab, ProfileTab::Followers | ProfileTab::Following)
        && user_id.is_none()
        && *target != ProfileTarget::Own
}

/// Whether a frame needs a full repaint because overlays that covered `was`
/// now cover only `now`: some covered cell is uncovered, and something that
/// draws into skipped cells (pixel images, OSC 8 links) may be under it.
fn overlay_needs_repaint(was: &[Rect], now: &[Rect], pixel_images: bool, hyperlinks: bool) -> bool {
    let uncovered = was
        .iter()
        .any(|w| !now.iter().any(|r| r.intersection(*w) == *w));
    uncovered && (pixel_images || hyperlinks)
}

fn first_line(s: &str) -> String {
    let line = s.lines().next().unwrap_or("").trim();
    if line.chars().count() <= 100 {
        line.to_string()
    } else {
        let truncated: String = line.chars().take(99).collect();
        format!("{truncated}…")
    }
}

#[cfg(test)]
mod input_tests;
#[cfg(test)]
mod lifecycle_tests;

#[cfg(test)]
mod tests {
    #[test]
    fn the_poll_runs_fast_until_the_stream_has_proved_itself() {
        // A freshly opened room has heard nothing, so the poll is the delivery
        // mechanism and must stay at the old chat-grade cadence.
        let now = 1_000_000_000;
        assert_eq!(
            super::circ_poll_interval(0, now).as_secs(),
            3,
            "nothing heard yet: poll like there is no stream at all",
        );
    }

    #[test]
    fn the_poll_backs_off_only_while_the_stream_is_carrying() {
        let now = 1_000_000_000;
        // Heard from a moment ago: the stream is doing the work.
        assert_eq!(super::circ_poll_interval(now - 1_000, now).as_secs(), 45);
        // Still inside the trust window, which is wider than Firebase's
        // keepalive spacing so an ordinary quiet gap is not mistaken for death.
        assert_eq!(super::circ_poll_interval(now - 89_000, now).as_secs(), 45);
    }

    #[test]
    fn the_poll_speeds_back_up_when_the_stream_goes_quiet() {
        // The property that makes the backoff safe: if the stream dies
        // mid-session, this self-corrects within one trust window rather than
        // leaving the reader on a 45s worst case.
        let now = 1_000_000_000;
        assert_eq!(
            super::circ_poll_interval(now - 91_000, now).as_secs(),
            3,
            "a stream that stopped talking is not a stream",
        );
    }

    #[test]
    fn a_clock_that_jumps_backwards_does_not_strand_the_poll() {
        // `saturating_sub` rather than a panic or a huge wrapped gap: a
        // timestamp in the future reads as recent, which errs toward the slow
        // poll only while the stream really was just heard from.
        let now = 1_000_000_000;
        assert_eq!(super::circ_poll_interval(now + 5_000, now).as_secs(), 45);
    }

    #[test]
    fn the_reconnect_ladder_ramps_then_holds() {
        // Ramp so a blip recovers almost at once, hold so a real outage is not
        // hammered. Attempt 0 is defensive: callers pass a 1-based count.
        let secs: Vec<u64> = (0..=MAX_RECONNECT_ATTEMPTS)
            .map(|n| super::reconnect_delay(n).as_secs())
            .collect();
        assert_eq!(secs, vec![1, 1, 2, 4, 8, 15, 15]);
    }

    #[test]
    fn the_ladder_spends_about_half_a_minute_before_giving_up() {
        // The budget before the header says "live updates lost": long enough
        // to ride out a blip, short enough that a reader is not left guessing.
        // Roughly three quarters of a minute of backoff, plus however long each
        // attempt itself takes to fail.
        let total: u64 = (1..=MAX_RECONNECT_ATTEMPTS)
            .map(|n| super::reconnect_delay(n).as_secs())
            .sum();
        assert_eq!(
            total, 45,
            "six attempts, delayed 1+2+4+8+15+15: the ladder holds at fifteen \
             seconds rather than ending, so the last two attempts cost the same"
        );
    }

    use super::*;

    /// Flatten a rendered test buffer into one string for substring assertions.
    fn buffer_text(buf: &ratatui::buffer::Buffer) -> String {
        buf.content.iter().map(|c| c.symbol()).collect()
    }

    fn test_app() -> App {
        // Port 1 refuses at once: a test that lets a spawned request run must
        // never reach the real API (its terms forbid automated traffic).
        let client = cs_api::Client::builder()
            .base_url_str("http://127.0.0.1:1")
            .and_then(cs_api::ClientBuilder::build)
            .expect("client builds");
        App::with_theme(client, "you@example.com".into(), ThemeKind::Cyber, None)
    }

    fn render_to_string(app: &App) -> String {
        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
        terminal.draw(|f| app.render(f)).expect("draw");
        buffer_text(terminal.backend().buffer())
    }

    #[test]
    fn the_tab_bar_draws_section_names_and_no_key_prefixes() {
        // The rendered token, not just `label()`: the bar used to prefix each
        // one with its number key ("1·Feed"), and that prefix would now be
        // advertising a key that does nothing.
        let mut app = test_app();
        app.screen = Screen::Feed(FeedScreen::new());
        app.current_root = Some(RootKind::Feed);
        let bar = render_to_string(&app)
            .lines()
            .next()
            .unwrap_or_default()
            .to_string();

        assert!(bar.contains("Feed"), "{bar}");
        assert!(
            !bar.contains("1·") && !bar.contains("2·"),
            "the bar still shows number keys: {bar}"
        );
    }

    #[test]
    fn menu_overlay_is_drawn_over_the_login_screen() {
        // Regression: opening the Esc menu on the login screen used to be
        // skipped by an early return in render(), so keystrokes routed to an
        // invisible menu and the UI appeared frozen.
        let mut app = test_app();
        assert!(app.screen.is_login());
        app.menu = Some(MenuOverlay::build(false, false, "cyber", None));
        let text = render_to_string(&app);
        assert!(text.contains("menu"), "menu title not drawn: {text:?}");
        assert!(text.contains("Quit"), "Quit item not drawn");
        assert!(text.contains("Cancel"), "Cancel item not drawn");
    }

    #[test]
    fn login_screen_without_menu_draws_no_menu_chrome() {
        let app = test_app();
        let text = render_to_string(&app);
        assert!(
            !text.contains("Cancel"),
            "menu chrome leaked with no menu open"
        );
    }

    fn key_event(code: KeyCode) -> Event {
        Event::Key(crossterm::event::KeyEvent::new(code, KeyModifiers::empty()))
    }

    fn ctrl_key_event(code: KeyCode) -> Event {
        Event::Key(crossterm::event::KeyEvent::new(code, KeyModifiers::CONTROL))
    }

    fn test_entry(post_id: &str) -> cs_api::Entry {
        cs_api::Entry {
            post_id: post_id.into(),
            author_id: "u".into(),
            author_username: "alice".into(),
            content: "hi".into(),
            title: None,
            slug: None,
            topics: vec![],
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

    fn test_reply(reply_id: &str, post_id: &str) -> cs_api::Reply {
        cs_api::Reply {
            reply_id: reply_id.into(),
            post_id: post_id.into(),
            author_id: "u".into(),
            author_username: "alice".into(),
            content: "yo".into(),
            parent_reply_id: None,
            attachments: vec![],
            created_at: None,
            edited_at: None,
            deleted: false,
        }
    }

    #[test]
    fn reply_page_for_a_different_post_is_ignored() {
        // Regression: a stale reply page (open A, pop, open B before A's replies
        // arrive) used to land on whatever PostDetail was active.
        let mut app = test_app();
        app.screen = Screen::PostDetail(PostDetailScreen::new(test_entry("B")));

        app.handle_bg_event(BgEvent::DetailRepliesInitial {
            post_id: "A".into(),
            result: Ok((vec![test_reply("r1", "A")], None)),
        });
        let Screen::PostDetail(s) = &app.screen else {
            panic!("expected PostDetail");
        };
        assert!(
            s.replies.is_empty(),
            "stale page for post A must not land on B"
        );

        // The matching page for B applies normally.
        app.handle_bg_event(BgEvent::DetailRepliesInitial {
            post_id: "B".into(),
            result: Ok((vec![test_reply("r1", "B")], None)),
        });
        let Screen::PostDetail(s) = &app.screen else {
            panic!("expected PostDetail");
        };
        assert_eq!(s.replies.len(), 1, "matching reply page should apply");
    }

    #[tokio::test]
    async fn backspace_pops_a_pushed_screen() {
        let mut app = test_app();
        app.push_screen(Screen::PostDetail(PostDetailScreen::new(test_entry("p1"))));
        assert!(matches!(app.screen, Screen::PostDetail(_)));
        app.handle_terminal_event(key_event(KeyCode::Backspace))
            .await;
        assert!(
            !matches!(app.screen, Screen::PostDetail(_)),
            "backspace should pop a pushed screen (global back)"
        );
    }

    fn test_notification(id: &str) -> cs_api::Notification {
        cs_api::Notification {
            notification_id: id.into(),
            kind: cs_api::NotificationType::Reply,
            read: false,
            created_at: None,
            actor_id: None,
            actor_username: None,
            target_id: None,
            target_type: None,
            reason: None,
            metadata: cs_api::NotificationMetadata::default(),
        }
    }

    /// An exact unread total, the shape every count below 101 arrives in
    /// (v0.8.6 § Unread Count).
    fn unread(count: u32) -> UnreadCount {
        UnreadCount { count, exact: true }
    }

    /// A total the server capped: more than 100 unread, so it counted only the
    /// 100 most recent and the badge must read "99+".
    fn capped_unread() -> UnreadCount {
        UnreadCount {
            count: 100,
            exact: false,
        }
    }

    #[test]
    fn mark_failed_rolls_back_read_flag_and_unread_count() {
        let mut app = test_app();
        let mut screen = NotificationsScreen::new();
        let _ = screen.apply_initial(Ok((vec![test_notification("n1")], None)));
        screen.mark_local("n1"); // optimistic read
        app.screen = Screen::Notifications(screen);
        app.unread_count = unread(2); // pretend 3 → 2 was applied optimistically

        app.handle_bg_event(BgEvent::NotificationMarkFailed {
            notification_id: "n1".into(),
        });

        let Screen::Notifications(s) = &app.screen else {
            panic!("expected Notifications");
        };
        assert!(!s.list.items[0].read, "read flag should roll back");
        assert_eq!(app.unread_count.count, 3, "unread count should be restored");
        assert!(app.toast.is_some(), "a warning toast should be shown");
    }

    #[test]
    fn bookmark_remove_failed_raises_a_warning_toast() {
        let mut app = test_app();
        app.handle_bg_event(BgEvent::BookmarkRemoveFailed);
        assert!(app.toast.is_some(), "a failed removal should warn the user");
    }

    fn kev(code: KeyCode) -> event::KeyEvent {
        event::KeyEvent::new(code, KeyModifiers::empty())
    }

    #[test]
    fn route_key_maps_feed_intents_to_actions() {
        // Direct, synchronous coverage of the Phase-1 router (no side effects).
        let mut feed = FeedScreen::new();
        feed.apply_initial(Ok((vec![test_entry("p1")], None)));
        let mut screen = Screen::Feed(feed);

        assert_eq!(
            App::route_key(&mut screen, kev(KeyCode::Enter)),
            Action::OpenPostDetailById {
                post_id: "p1".into(),
                highlight_reply_id: None,
            }
        );
        assert_eq!(
            App::route_key(&mut screen, kev(KeyCode::Char('c'))),
            Action::StartComposeEntry
        );
        assert_eq!(
            App::route_key(&mut screen, kev(KeyCode::Char('b'))),
            Action::BookmarkPost {
                post_id: "p1".into()
            }
        );
        assert_eq!(
            App::route_key(&mut screen, kev(KeyCode::Char('x'))),
            Action::None
        );
    }

    fn kev_ctrl(code: KeyCode) -> event::KeyEvent {
        event::KeyEvent::new(code, KeyModifiers::CONTROL)
    }

    fn editor(initial: &str) -> Screen {
        Screen::Editor(EditorScreen::new(EditorPurpose::ReEditBody, initial))
    }

    #[test]
    fn editor_screen_accepts_text_input() {
        // Printable keys (digits, ?, i, S, ...) must reach the editor, not the
        // global shortcuts.
        assert!(editor("").accepts_text_input());
    }

    #[test]
    fn route_key_maps_editor_intents_to_actions() {
        let mut screen = editor("hello");
        assert_eq!(
            App::route_key(&mut screen, kev_ctrl(KeyCode::Char('d'))),
            Action::EditorSave
        );
        assert_eq!(
            App::route_key(&mut screen, kev_ctrl(KeyCode::Char('c'))),
            Action::EditorCancel
        );
        assert_eq!(
            App::route_key(&mut screen, kev(KeyCode::Char('x'))),
            Action::None
        );
    }

    #[tokio::test]
    async fn compose_entry_opens_the_builtin_editor_over_the_feed() {
        let mut app = test_app();
        let mut feed = FeedScreen::new();
        feed.apply_initial(Ok((vec![test_entry("p1")], None)));
        app.screen = Screen::Feed(feed);
        app.current_root = Some(RootKind::Feed);
        app.handle_terminal_event(key_event(KeyCode::Char('c')))
            .await;
        assert!(
            matches!(app.screen, Screen::Editor(_)),
            "c opens the built-in editor"
        );
        assert!(
            matches!(app.back_stack.last(), Some(Screen::Feed(_))),
            "the originating feed is preserved beneath the editor"
        );
    }

    fn test_conversation() -> CmailConversation {
        CmailConversation {
            conversation_id: "c1".into(),
            other_user: cs_api::CmailUser {
                user_id: "u1".into(),
                username: "alice".into(),
                display_name: None,
                profile_picture_url: None,
                deleted: false,
            },
            last_message: None,
            last_message_at: None,
            unread_count: 0,
        }
    }

    #[tokio::test]
    async fn cmail_ctrl_e_expands_the_inline_composer_into_the_builtin_editor() {
        let mut app = test_app();
        app.screen = Screen::Cmail(CmailScreen::for_open_conversation(test_conversation()));
        app.current_root = Some(RootKind::Cmail);

        // Focus the inline composer, type a draft, then Ctrl+E to expand.
        app.handle_terminal_event(key_event(KeyCode::Char('c')))
            .await;
        app.handle_terminal_event(key_event(KeyCode::Char('h')))
            .await;
        app.handle_terminal_event(key_event(KeyCode::Char('i')))
            .await;
        app.handle_terminal_event(ctrl_key_event(KeyCode::Char('e')))
            .await;

        let Screen::Editor(ed) = &app.screen else {
            panic!("Ctrl+E in the C-Mail composer should open the built-in editor");
        };
        assert_eq!(
            ed.purpose(),
            &EditorPurpose::CmailMessage {
                conversation_id: "c1".into()
            }
        );
        assert_eq!(ed.content(), "hi", "the editor is prefilled with the draft");
        assert!(
            matches!(app.back_stack.last(), Some(Screen::Cmail(_))),
            "the C-Mail conversation stays beneath the editor for cancel/save"
        );
    }

    // A tokio runtime is needed: returning the draft to the composer resumes
    // the typing heartbeat, which spawns.
    #[tokio::test]
    async fn cmail_editor_save_returns_text_to_the_inline_composer() {
        let mut app = test_app();
        app.screen = Screen::Cmail(CmailScreen::for_open_conversation(test_conversation()));
        app.push_screen(Screen::Editor(EditorScreen::new(
            EditorPurpose::CmailMessage {
                conversation_id: "c1".into(),
            },
            "hello from c-mail",
        )));

        app.editor_save();

        let Screen::Cmail(cmail) = &app.screen else {
            panic!("editor save should return to C-Mail, not leave the editor");
        };
        assert!(
            cmail.is_text_input(),
            "the composer is focused for a final review"
        );
        assert_eq!(cmail.draft_for_test(), "hello from c-mail");
    }

    #[test]
    fn editor_save_newbody_opens_compose_confirm_and_keeps_originator() {
        let mut app = test_app();
        app.screen = Screen::Feed(FeedScreen::new());
        let mut ed = EditorScreen::new(
            EditorPurpose::NewBody {
                kind: ComposeKind::NewEntry,
                prefill_topics: vec!["music".into()],
            },
            "",
        );
        ed.paste("hello world");
        app.push_screen(Screen::Editor(ed));
        app.editor_save();
        let Screen::Compose(c) = &app.screen else {
            panic!("expected compose confirm after save");
        };
        assert_eq!(c.content, "hello world");
        assert_eq!(c.topics_input, "music");
        assert!(
            matches!(app.back_stack.last(), Some(Screen::Feed(_))),
            "Esc from the confirm screen must return to the feed"
        );
    }

    #[test]
    fn editor_reedit_roundtrip_preserves_compose_fields() {
        let mut app = test_app();
        let mut compose = ComposeScreen::new(ComposeKind::NewEntry, "old body".to_string());
        compose.title_input = "My Title".into();
        compose.topics_input = "a, b".into();
        app.screen = Screen::Compose(compose);
        // Ctrl+E pushed the editor over the compose screen.
        app.push_screen(editor("old body"));
        if let Screen::Editor(s) = &mut app.screen {
            s.paste(" + new");
        }
        app.editor_save();
        let Screen::Compose(c) = &app.screen else {
            panic!("expected to land back on compose");
        };
        assert_eq!(c.content, "old body + new");
        assert_eq!(c.title_input, "My Title", "title preserved");
        assert_eq!(c.topics_input, "a, b", "topics preserved");
    }

    #[tokio::test]
    async fn paste_event_routes_to_the_editor() {
        let mut app = test_app();
        app.screen = editor("");
        app.handle_terminal_event(Event::Paste("a\nb".into())).await;
        let Screen::Editor(s) = &app.screen else {
            panic!("still on editor");
        };
        assert_eq!(s.content(), "a\nb");
    }

    #[tokio::test]
    async fn paste_event_into_login_stays_single_line() {
        // Bracketed paste into a single-line field collapses newlines so it can't
        // break out of the field or trigger submit.
        let mut app = test_app();
        assert!(app.screen.is_login());
        app.handle_terminal_event(Event::Paste("a\nb".into())).await;
        let text = render_to_string(&app);
        assert!(
            text.contains("a b"),
            "newline collapsed to a space: {text:?}"
        );
    }

    #[tokio::test]
    async fn editor_ctrl_c_cancels_back_to_originator() {
        let mut app = test_app();
        app.screen = Screen::Feed(FeedScreen::new());
        app.push_screen(editor("draft"));
        app.handle_terminal_event(Event::Key(kev_ctrl(KeyCode::Char('c'))))
            .await;
        assert!(
            matches!(app.screen, Screen::Feed(_)),
            "Ctrl+C discards and returns to the feed"
        );
    }

    #[tokio::test]
    async fn editor_esc_cancels_back_to_originator() {
        let mut app = test_app();
        app.screen = Screen::Feed(FeedScreen::new());
        app.push_screen(editor("draft"));
        app.handle_terminal_event(key_event(KeyCode::Esc)).await;
        assert!(
            matches!(app.screen, Screen::Feed(_)),
            "Esc pops the editor via the global back handler"
        );
    }

    #[tokio::test]
    async fn feed_enter_opens_the_post_via_fast_path() {
        let mut app = test_app();
        let mut feed = FeedScreen::new();
        feed.apply_initial(Ok((vec![test_entry("p1")], None)));
        app.screen = Screen::Feed(feed);
        app.current_root = Some(RootKind::Feed);
        app.handle_terminal_event(key_event(KeyCode::Enter)).await;
        assert!(
            matches!(app.screen, Screen::PostDetail(_)),
            "enter routes through OpenPostDetailById to the post detail"
        );
    }

    #[tokio::test]
    async fn topic_feed_enter_opens_the_post() {
        let mut app = test_app();
        let mut tf = TopicFeedScreen::new("music".into());
        tf.apply_initial(Ok((vec![test_entry("p1")], None)));
        app.screen = Screen::TopicFeed(tf);
        app.handle_terminal_event(key_event(KeyCode::Enter)).await;
        assert!(matches!(app.screen, Screen::PostDetail(_)));
    }

    #[tokio::test]
    async fn enter_on_a_deleted_cached_entry_skips_the_fast_path() {
        // #22: a refresh can tombstone a cached entry; opening it must fetch
        // fresh rather than show a stale shell, so the fast path is skipped and
        // the (async) slow fetch leaves the screen on the feed for now.
        let mut app = test_app();
        let mut feed = FeedScreen::new();
        let mut e = test_entry("p1");
        e.deleted = true;
        feed.apply_initial(Ok((vec![e], None)));
        app.screen = Screen::Feed(feed);
        app.current_root = Some(RootKind::Feed);
        app.handle_terminal_event(key_event(KeyCode::Enter)).await;
        assert!(
            matches!(app.screen, Screen::Feed(_)),
            "deleted cached entry must not fast-path into a stale detail view"
        );
    }

    #[tokio::test]
    async fn toggling_topic_follow_updates_state_optimistically() {
        let mut app = test_app();
        let mut s = TopicsScreen::new();
        s.set_topics(
            vec![cs_api::Topic {
                slug: "music".into(),
                post_count: 1,
            }],
            true,
        );
        app.screen = Screen::Topics(s);
        app.current_root = Some(RootKind::Topics);
        app.topic_prefs_known = true;

        app.handle_terminal_event(key_event(KeyCode::Char('f')))
            .await;
        assert!(
            app.topic_follows.iter().any(|s| s == "music"),
            "follow applied optimistically"
        );

        app.handle_terminal_event(key_event(KeyCode::Char('f')))
            .await;
        assert!(
            !app.topic_follows.iter().any(|s| s == "music"),
            "pressing f again unfollows"
        );
    }

    #[tokio::test]
    async fn a_new_post_starts_as_public_as_the_account_says() {
        let post = |app: &mut App, kind: ComposeKind| {
            app.screen = Screen::Editor(EditorScreen::new(
                EditorPurpose::NewBody {
                    kind,
                    prefill_topics: Vec::new(),
                },
                "hello",
            ));
            app.editor_save();
            match &app.screen {
                Screen::Compose(s) => s.is_public,
                _ => panic!("expected the options screen"),
            }
        };
        let mut app = test_app();
        assert!(
            !post(&mut app, ComposeKind::NewEntry),
            "private until known"
        );
        app.handle_bg_event(BgEvent::PublicByDefault(true));
        assert!(post(&mut app, ComposeKind::NewEntry));
        assert!(
            !post(&mut app, ComposeKind::NewNote),
            "a note has no such flag"
        );
        app.handle_bg_event(BgEvent::PublicByDefault(false));
        assert!(!post(&mut app, ComposeKind::NewEntry));
    }

    #[test]
    fn topic_prefs_loaded_populates_state() {
        let mut app = test_app();
        app.screen = Screen::Topics(TopicsScreen::new());
        app.handle_bg_event(BgEvent::TopicPrefsLoaded {
            epoch: app.topic_prefs_epoch,
            result: Ok((vec!["music".into()], vec!["spam".into()])),
        });
        assert_eq!(app.topic_follows, vec!["music".to_string()]);
        assert_eq!(app.topic_mutes, vec!["spam".to_string()]);
        assert!(app.topic_prefs_loaded);
    }

    #[test]
    fn topic_prefs_loaded_for_a_previous_account_are_dropped() {
        // Not through `logout()`: it deletes the saved session file, which in
        // a test run is the developer's real one. Bumping the epoch is the part
        // of logout this guards.
        let mut app = test_app();
        app.screen = Screen::Topics(TopicsScreen::new());
        let stale = app.topic_prefs_epoch;
        app.topic_prefs_epoch = app.topic_prefs_epoch.wrapping_add(1);
        app.handle_bg_event(BgEvent::TopicPrefsLoaded {
            epoch: stale,
            result: Ok((vec!["theirs".into()], vec!["also-theirs".into()])),
        });
        assert!(app.topic_follows.is_empty());
        assert!(app.topic_mutes.is_empty());
        assert!(
            !app.topic_prefs_loaded,
            "the new account still loads its own"
        );
    }

    #[test]
    fn feed_image_bytes_reach_the_feed_under_an_open_post() {
        // The feed hands out fetches, the reader opens a post before they
        // land: the bytes belong to the feed, which is now in the back stack.
        let mut app = test_app();
        app.screen = Screen::Feed(FeedScreen::new());
        app.push_screen(Screen::PostDetail(PostDetailScreen::new(test_entry("p1"))));
        app.handle_bg_event(BgEvent::ImageFetched {
            owner: ImageOwner::Feed,
            url: "https://x/a.png".into(),
            result: Ok(vec![1, 2, 3]),
        });
        let Some(Screen::Feed(feed)) = app.back_stack.last() else {
            panic!("the feed is under the post");
        };
        assert_eq!(
            feed.held_image_bytes("https://x/a.png"),
            Some(vec![1, 2, 3])
        );
    }

    #[test]
    fn a_failed_note_delete_says_so() {
        // Off the journal, so no re-read is spawned (a plain test has no
        // runtime); the toast is the part under test.
        let mut app = test_app();
        app.screen = Screen::Feed(FeedScreen::new());
        app.current_root = Some(RootKind::Feed);
        app.handle_bg_event(BgEvent::NoteDeleted(Err("forbidden".into())));
        let text = render_to_string(&app);
        assert!(text.contains("couldn't delete the note"), "{text}");
    }

    #[test]
    fn a_help_reply_stays_in_the_transcript() {
        // `/help` posts nothing and answers inline. The post-send reload is an
        // initial load that replaces the transcript, and it used to wipe the
        // reply about one round trip after it appeared. A plain `#[test]` has
        // no runtime, so a reload spawned here would panic the test outright.
        let mut app = test_app();
        app.screen = Screen::Circ(circ_room_screen("general", Vec::new()));
        app.current_root = Some(RootKind::Circ);
        app.handle_bg_event(BgEvent::CircSent {
            room_id: "general".into(),
            content: "/help".into(),
            reply: Some("Commands: /me /dice /8ball".into()),
            result: Ok(()),
        });
        let text = render_to_string(&app);
        assert!(text.contains("Commands: /me /dice /8ball"), "{text}");
    }

    #[tokio::test]
    async fn an_offline_circ_send_is_kept_as_failed_and_stays_retryable() {
        // The room moves the message into its pending list before the offline
        // gate runs. Stopping at the gate used to leave "sending…" forever,
        // with the draft already cleared and Ctrl+R unable to reach it.
        let mut app = test_app();
        app.screen = Screen::Circ(circ_room_screen("general", Vec::new()));
        app.current_root = Some(RootKind::Circ);
        app.offline = true;

        for c in "hello room".chars() {
            app.handle_terminal_event(key_event(KeyCode::Char(c))).await;
        }
        app.handle_terminal_event(key_event(KeyCode::Enter)).await;
        // The offline toast sits over the row; it is not what is under test.
        app.toast = None;
        let text = render_to_string(&app);
        assert!(text.contains("hello room"), "the text is kept: {text}");
        assert!(text.contains("not sent"), "and marked failed: {text}");
        assert!(!text.contains("sending…"), "not left pending: {text}");

        // A retry refused the same way stays failed rather than going pending.
        app.handle_terminal_event(ctrl_key_event(KeyCode::Char('r')))
            .await;
        app.toast = None;
        let text = render_to_string(&app);
        assert!(text.contains("not sent"), "{text}");
        assert!(!text.contains("sending…"), "{text}");
    }

    #[tokio::test]
    async fn offline_blocks_an_optimistic_write_with_a_toast() {
        let mut app = test_app();
        let mut screen = NotificationsScreen::new();
        let _ = screen.apply_initial(Ok((vec![test_notification("n1")], None)));
        app.screen = Screen::Notifications(screen);
        app.current_root = Some(RootKind::Notifications);
        app.unread_count = unread(3);
        app.offline = true;

        // `m` on the unread item would normally mark it read optimistically.
        app.handle_terminal_event(key_event(KeyCode::Char('m')))
            .await;

        let Screen::Notifications(s) = &app.screen else {
            panic!("expected Notifications");
        };
        assert!(
            !s.list.items[0].read,
            "offline write must not optimistically mark"
        );
        assert_eq!(
            app.unread_count.count, 3,
            "unread count unchanged while offline"
        );
        assert!(app.toast.is_some(), "offline write surfaces a toast");
    }

    #[test]
    fn rate_limit_countdown_is_not_clobbered_by_a_failure_event() {
        // The ApiSignal (rate-limit countdown) is queued just ahead of the
        // failure event; the generic warning must not overwrite it.
        let mut app = test_app();
        app.handle_api_signal(ApiSignal::RateLimited {
            retry_after_secs: 8,
        });
        app.handle_bg_event(BgEvent::BookmarkRemoveFailed);
        let text = render_to_string(&app);
        assert!(
            text.contains("rate limited"),
            "rate-limit countdown should survive the failure event: {text}"
        );
    }

    #[tokio::test]
    async fn question_mark_toggles_help_on_read_screens() {
        let mut app = test_app();
        app.screen = Screen::Feed(FeedScreen::new()); // not a text-input screen
        app.handle_terminal_event(key_event(KeyCode::Char('?')))
            .await;
        assert!(app.help.is_some(), "? should open help on the feed");
        // The overlay scrolls now, so `j` moves its body instead of closing it.
        app.handle_terminal_event(key_event(KeyCode::Char('j')))
            .await;
        assert!(
            app.help.is_some(),
            "j scrolls the overlay, it doesn't close"
        );
        app.handle_terminal_event(key_event(KeyCode::Esc)).await;
        assert!(app.help.is_none(), "a non-scroll key dismisses help");
    }

    #[tokio::test]
    async fn question_mark_is_text_on_the_login_screen() {
        let mut app = test_app(); // starts on Login (text input)
        app.handle_terminal_event(key_event(KeyCode::Char('?')))
            .await;
        assert!(
            app.help.is_none(),
            "? must not open help while typing into login"
        );
    }

    #[test]
    fn help_overlay_renders_over_a_screen() {
        let mut app = test_app();
        app.help = Some(HelpOverlay::new());
        let text = render_to_string(&app);
        assert!(text.contains("help"), "help title not drawn");
        assert!(text.contains("Sections"), "help body not drawn");
    }

    #[tokio::test]
    async fn the_arrows_move_between_sections_from_a_read_screen() {
        let mut app = test_app();
        app.screen = Screen::Feed(FeedScreen::new());
        app.current_root = Some(RootKind::Feed);
        app.handle_terminal_event(key_event(KeyCode::Right)).await;
        assert!(
            matches!(app.screen, Screen::Notifications(_)),
            "Right should move to the next section"
        );
        app.handle_terminal_event(key_event(KeyCode::Left)).await;
        assert!(
            matches!(app.screen, Screen::Feed(_)),
            "Left should move back"
        );
    }

    #[tokio::test]
    async fn a_digit_no_longer_navigates_anywhere() {
        // The `1`-`0` jump keys went when Programs made an eleventh section.
        // A digit is now an ordinary character: it reaches the screen, which on
        // the feed means it does nothing at all.
        for digit in ['1', '2', '9', '0'] {
            let mut app = test_app();
            app.screen = Screen::Feed(FeedScreen::new());
            app.current_root = Some(RootKind::Feed);
            app.handle_terminal_event(key_event(KeyCode::Char(digit)))
                .await;
            assert!(
                matches!(app.screen, Screen::Feed(_)),
                "{digit} must not navigate"
            );
            assert_eq!(app.current_root, Some(RootKind::Feed));
        }
    }

    #[tokio::test]
    async fn the_programs_section_is_reachable_by_cycling_to_it() {
        let mut app = test_app();
        app.screen = Screen::Guilds(GuildsScreen::new());
        app.current_root = Some(RootKind::Guilds);
        app.handle_terminal_event(key_event(KeyCode::Right)).await;
        assert!(
            matches!(app.screen, Screen::Programs(_)),
            "Programs sits after Guilds"
        );
        assert_eq!(app.current_root, Some(RootKind::Programs));
    }

    #[tokio::test]
    async fn esc_in_a_programs_sub_mode_closes_it_without_leaving_the_section() {
        // Programs is a root, so Esc at its top level opens the overlay menu.
        // A form open over it has to get Esc first, or cancelling one would
        // drop the reader out of the section.
        let mut app = test_app();
        let mut screen = ProgramsScreen::new();
        screen.handle_key(crossterm::event::KeyEvent::new(
            KeyCode::Char('P'),
            KeyModifiers::SHIFT,
        ));
        app.screen = Screen::Programs(screen);
        app.current_root = Some(RootKind::Programs);

        app.handle_terminal_event(key_event(KeyCode::Esc)).await;
        assert!(
            matches!(app.screen, Screen::Programs(_)),
            "Esc closed the form, not the section"
        );
        assert!(app.menu.is_none(), "and did not open the menu");

        // A second Esc, now at the gallery, does open the menu.
        app.handle_terminal_event(key_event(KeyCode::Esc)).await;
        assert!(app.menu.is_some());
    }

    /// Build a loaded Settings screen focused on the field at `idx`.
    fn settings_focused(idx: usize) -> Screen {
        let mut s = SettingsScreen::new();
        s.apply_loaded(Ok(Settings::default()));
        s.focused = idx;
        Screen::Settings(s)
    }

    #[tokio::test]
    async fn settings_lets_the_section_arrows_through() {
        // Settings captures no free text, so header nav must leave it like any
        // read screen — on a toggle field and on a cyclable choice field alike
        // (space cycles a choice, the arrows never do).
        for idx in [0, 13] {
            let mut app = test_app();
            app.screen = settings_focused(idx);
            app.current_root = Some(RootKind::Settings);
            app.handle_terminal_event(key_event(KeyCode::Left)).await;
            assert!(
                matches!(app.screen, Screen::Programs(_)),
                "Left from Settings reaches the section before it (field {idx})"
            );
        }
    }

    // --- Phase 7.3: reliability signals -------------------------------------

    fn drain_signal(rx: &mut BgReceiver) -> ApiSignal {
        match rx.try_recv() {
            Ok(BgEvent::ApiSignal(s)) => s,
            other => panic!("expected an ApiSignal, got {other:?}"),
        }
    }

    #[test]
    fn note_api_err_classifies_and_preserves_message() {
        let (tx, mut rx) = bg_channel();

        // Rate limited → carries the retry hint; the display string still flows
        // through to the per-screen path unchanged.
        let msg = note_api_err(
            &tx,
            ApiError::RateLimited {
                retry_after_secs: 12,
            },
        );
        assert!(
            msg.contains("retry after 12s"),
            "display string lost: {msg}"
        );
        assert!(matches!(
            drain_signal(&mut rx),
            ApiSignal::RateLimited {
                retry_after_secs: 12
            }
        ));

        // Unauthorized → terminal session-expiry (refresh already failed upstream).
        let _ = note_api_err(&tx, ApiError::Unauthorized);
        assert!(matches!(drain_signal(&mut rx), ApiSignal::SessionExpired));

        // A server-origin error proves we're online.
        let _ = note_api_err(&tx, ApiError::NotImplemented);
        assert!(matches!(drain_signal(&mut rx), ApiSignal::Online));
    }

    #[test]
    fn offline_signal_toggles_indicator() {
        let mut app = test_app();
        app.handle_api_signal(ApiSignal::Offline);
        assert!(app.offline);
        app.handle_api_signal(ApiSignal::Online);
        assert!(!app.offline);
    }

    #[test]
    fn rate_limited_signal_shows_toast_and_is_online() {
        let mut app = test_app();
        app.offline = true;
        app.handle_api_signal(ApiSignal::RateLimited {
            retry_after_secs: 8,
        });
        assert!(
            app.toast.is_some(),
            "rate-limit signal should raise a toast"
        );
        assert!(!app.offline, "a rate-limit response proves we're online");
    }

    #[test]
    fn unread_count_event_clears_offline_and_reaches_the_screen() {
        let mut app = test_app();
        let mut screen = NotificationsScreen::new();
        let _ = screen.apply_initial(Ok((vec![test_notification("n1")], None)));
        app.screen = Screen::Notifications(screen);
        app.current_root = Some(RootKind::Notifications);
        app.offline = true;
        app.handle_bg_event(BgEvent::UnreadCount(
            app.unread_epoch.load(Ordering::SeqCst),
            unread(4),
        ));
        assert!(!app.offline, "a successful poll is an online heartbeat");
        assert_eq!(app.unread_count.count, 4);
        assert!(app.unread_count.exact);
        let text = render_to_string(&app);
        assert!(
            text.contains("4 unread"),
            "the screen gets the figure too, for its status line: {text:?}"
        );
    }

    #[test]
    fn session_expiry_arms_logout_only_when_authenticated() {
        // On the login screen the signal is a no-op (we're already logged out).
        let mut app = test_app();
        assert!(app.screen.is_login());
        app.handle_api_signal(ApiSignal::SessionExpired);
        assert!(app.pending_logout.is_none());

        // On an authenticated screen it arms a logout carrying a reason.
        app.screen = Screen::Feed(FeedScreen::new());
        app.handle_api_signal(ApiSignal::SessionExpired);
        assert!(app
            .pending_logout
            .as_deref()
            .is_some_and(|r| r.contains("expired")));
    }

    #[test]
    fn an_account_refusal_ends_the_session_and_says_why() {
        let (tx, mut rx) = bg_channel();
        let msg = note_api_err(
            &tx,
            ApiError::Account {
                status: cs_api::AccountStatus::Deleted,
                message: "Account is deleted".into(),
            },
        );
        assert!(msg.contains("deleted"), "{msg}");
        assert!(matches!(
            drain_signal(&mut rx),
            ApiSignal::AccountRefused(cs_api::AccountStatus::Deleted)
        ));

        let mut app = test_app();
        app.handle_api_signal(ApiSignal::AccountRefused(cs_api::AccountStatus::Banned));
        assert!(app.pending_logout.is_none(), "already on login");

        app.screen = Screen::Feed(FeedScreen::new());
        app.pending_logout = Some("Session expired — please sign in again.".into());
        app.handle_api_signal(ApiSignal::AccountRefused(
            cs_api::AccountStatus::DeletionPending,
        ));
        assert_eq!(
            app.pending_logout.as_deref(),
            Some("Your account is scheduled for deletion, sign in again to keep it."),
            "the real reason replaces the generic one"
        );
    }

    #[test]
    fn attendance_reaches_a_post_under_another_screen() {
        let mut app = test_app();
        let mut entry = test_entry("p1");
        entry.event = Some(cs_api::Event {
            title: "Party".into(),
            location: None,
            link: None,
            start_at: time::OffsetDateTime::now_utc() + time::Duration::days(2),
            end_at: None,
            utc_offset_minutes: 0,
        });
        app.screen = Screen::PostDetail(PostDetailScreen::new(entry));
        if let Screen::PostDetail(s) = &mut app.screen {
            s.attend_pending = true;
        }
        app.push_screen(Screen::Compose(ComposeScreen::new(
            ComposeKind::NewEntry,
            "draft".into(),
        )));
        app.handle_bg_event(BgEvent::Attendance {
            post_id: "p1".into(),
            toggled: true,
            result: Ok(cs_api::Attendance {
                post_id: "p1".into(),
                attending: true,
                attendees_count: 1,
                open: true,
            }),
        });
        app.pop_screen();
        let Screen::PostDetail(s) = &app.screen else {
            panic!("post detail");
        };
        assert!(!s.attend_pending, "the key works again");
        assert!(s.attendance.as_ref().is_some_and(|a| a.attending));
    }

    #[test]
    fn shuffle_says_which_genre_it_is_looking_for() {
        assert_eq!(
            shuffle_hunting(Some("ambient")),
            "shuffle on · finding ambient tracks…"
        );
        assert_eq!(
            shuffle_hunting(None),
            "shuffle on · finding a jukebox post…"
        );
    }

    #[test]
    fn a_refused_login_says_what_went_wrong() {
        // The server's 401 for bad credentials decodes to `Unauthorized`,
        // whose ordinary wording ("session expired") is wrong on this screen.
        let text = login_error_text(&ApiError::Unauthorized).unwrap();
        let mut screen = crate::ui::login::LoginScreen::new("a@b".into());
        screen.finish_submit(Err(text));
        assert_eq!(
            screen.error.as_deref(),
            Some("Incorrect email or password.")
        );

        let deleting = ApiError::Account {
            status: cs_api::AccountStatus::DeletionPending,
            message: String::new(),
        };
        assert!(login_error_text(&deleting).unwrap().contains("website"));

        // Everything else takes the ordinary path, and the screen still
        // recognises the conditions it words itself.
        let limited = ApiError::RateLimited {
            retry_after_secs: 30,
        };
        assert_eq!(login_error_text(&limited), None);
        let mut screen = crate::ui::login::LoginScreen::new("a@b".into());
        screen.finish_submit(Err(limited.user_message()));
        assert!(screen
            .error
            .as_deref()
            .unwrap()
            .starts_with("Too many attempts"));
    }

    #[tokio::test]
    async fn a_partial_settings_reply_never_blanks_the_screen() {
        let mut app = test_app();
        let mut screen = SettingsScreen::new();
        screen.apply_loaded(Ok(Settings {
            hide_images_in_feed: Some(true),
            ..Settings::default()
        }));
        app.screen = Screen::Settings(screen);
        // § Update Settings documents no reply; this one names nothing.
        app.handle_bg_event(BgEvent::SettingsSaved(Ok(Settings::default())));
        let Screen::Settings(s) = &app.screen else {
            panic!("settings");
        };
        assert!(
            s.bools.contains(&Some(true)),
            "what the reader saved is still on screen"
        );
    }

    #[test]
    fn a_re_read_entry_reaches_the_feed_under_the_post() {
        let mut app = test_app();
        let mut held = test_entry("p1");
        held.event = Some(cs_api::Event {
            title: "Party".into(),
            location: None,
            link: None,
            start_at: time::OffsetDateTime::now_utc() + time::Duration::days(2),
            end_at: None,
            utc_offset_minutes: 0,
        });
        let mut feed = FeedScreen::new();
        feed.list.apply_initial(Ok((vec![held.clone()], None)));
        app.screen = Screen::Feed(feed);
        app.push_screen(Screen::PostDetail(PostDetailScreen::new(held)));

        // The author removed the event; the re-read comes back without it.
        app.apply_refreshed_entry("p1", test_entry("p1"));
        app.pop_screen();
        let Screen::Feed(f) = &app.screen else {
            panic!("feed");
        };
        assert!(
            f.list.items[0].event.is_none(),
            "the row drops the old event"
        );
    }

    #[test]
    fn a_refused_reply_says_replies_are_off() {
        let forbidden = ApiError::Api {
            code: ErrorCode::Forbidden,
            message: String::new(),
            status: 403,
        };
        assert_eq!(
            reply_error_text(&forbidden).as_deref(),
            Some("replies are turned off on this post")
        );
        let account = ApiError::Account {
            status: cs_api::AccountStatus::Banned,
            message: String::new(),
        };
        assert_eq!(reply_error_text(&account), None);
    }

    #[tokio::test]
    async fn an_already_deleted_circ_message_is_tombstoned() {
        // § Delete Your Message: 409 "already deleted". The message is gone
        // server-side, so it must not keep showing its text here.
        let mut app = test_app();
        app.screen = Screen::Circ(circ_room_screen(
            "general",
            vec![circ_message("m1", "neo", "regrettable")],
        ));
        app.current_root = Some(RootKind::Circ);
        app.handle_bg_event(BgEvent::CircMessageDeleted {
            room_id: "general".into(),
            message_id: "m1".into(),
            result: Err("already deleted".into()),
            already_deleted: true,
        });
        let text = render_to_string(&app);
        assert!(!text.contains("regrettable"), "the body is gone: {text:?}");
    }

    #[test]
    fn a_burst_of_conversation_changes_is_drained_at_once() {
        let event = |kind| {
            Ok(SseEvent {
                kind,
                data: serde_json::Value::Null,
            })
        };
        let (tx, mut rx) = mpsc::channel(16);
        for kind in [
            SseEventKind::Patch,
            SseEventKind::KeepAlive,
            SseEventKind::Put,
            SseEventKind::Patch,
        ] {
            tx.try_send(event(kind)).unwrap();
        }
        assert_eq!(
            drain_pokes(&mut rx),
            Drained::Changed,
            "four events, one refresh"
        );
        assert_eq!(
            drain_pokes(&mut rx),
            Drained::Quiet,
            "and the queue is empty"
        );

        tx.try_send(event(SseEventKind::KeepAlive)).unwrap();
        assert_eq!(drain_pokes(&mut rx), Drained::Quiet);
        tx.try_send(event(SseEventKind::Patch)).unwrap();
        tx.try_send(event(SseEventKind::Cancel)).unwrap();
        assert_eq!(drain_pokes(&mut rx), Drained::Cancelled);
        tx.try_send(event(SseEventKind::AuthRevoked)).unwrap();
        assert_eq!(drain_pokes(&mut rx), Drained::Closed);
        drop(tx);
        assert_eq!(drain_pokes(&mut rx), Drained::Closed);
    }

    #[test]
    fn a_sentence_is_capitalised_and_stopped() {
        assert_eq!(
            sentence("your account is banned"),
            "Your account is banned."
        );
        assert_eq!(sentence("done."), "Done.");
        assert_eq!(sentence(""), "");
    }

    #[test]
    fn attend_refusals_say_what_they_mean() {
        let api = |code| ApiError::Api {
            code,
            message: String::new(),
            status: code.http_status(),
        };
        assert!(attend_error(&api(ErrorCode::Conflict))
            .unwrap()
            .contains("closed"));
        assert!(attend_error(&api(ErrorCode::ValidationError))
            .unwrap()
            .contains("no event"));
        assert!(attend_error(&api(ErrorCode::InternalError)).is_none());
        // An account refusal goes to the signal path, never a per-action line.
        let account = ApiError::Account {
            status: cs_api::AccountStatus::Banned,
            message: String::new(),
        };
        assert!(attend_error(&account).is_none());
    }

    #[test]
    fn offline_marker_renders_in_tab_bar() {
        let mut app = test_app();
        app.screen = Screen::Feed(FeedScreen::new());
        app.current_root = Some(RootKind::Feed);
        app.offline = true;
        let text = render_to_string(&app);
        assert!(
            text.contains("offline"),
            "offline marker missing from tab bar: {text:?}"
        );
    }

    #[test]
    fn rate_limit_toast_renders_over_a_screen() {
        let mut app = test_app();
        app.screen = Screen::Feed(FeedScreen::new());
        app.current_root = Some(RootKind::Feed);
        app.toast = Some(Toast::rate_limited(10));
        let text = render_to_string(&app);
        assert!(
            text.contains("rate limited"),
            "toast text missing: {text:?}"
        );
    }

    #[test]
    fn tick_does_not_clear_a_live_toast() {
        let mut app = test_app();
        app.toast = Some(Toast::rate_limited(30));
        app.tick_toast();
        assert!(app.toast.is_some(), "a live toast must survive a tick");
    }

    #[test]
    fn custom_theme_joins_the_cycle_when_configured() {
        let mut app = test_app();
        // No custom palette → only the built-ins.
        let built_in = ThemeKind::ALL.len();
        assert_eq!(app.available_theme_kinds().len(), built_in);
        assert!(!app.available_theme_kinds().contains(&ThemeKind::Custom));

        // With a custom palette → Custom is appended and resolves to it.
        let custom = Theme::dark();
        app.custom_theme = Some(custom.clone());
        let kinds = app.available_theme_kinds();
        assert_eq!(kinds.len(), built_in + 1);
        assert_eq!(kinds.last(), Some(&ThemeKind::Custom));
        assert_eq!(app.resolve_theme(ThemeKind::Custom).accent, custom.accent);

        // Without one, resolving Custom safely falls back to cyber.
        app.custom_theme = None;
        assert_eq!(
            app.resolve_theme(ThemeKind::Custom).accent,
            Theme::cyber().accent
        );
    }

    #[test]
    fn bookmark_result_raises_a_toast() {
        let mut app = test_app();
        app.handle_bg_event(BgEvent::BookmarkCreated(Ok("bm1".into())));
        assert!(app.toast.is_some(), "a successful bookmark should confirm");
        app.toast = None;
        app.handle_bg_event(BgEvent::BookmarkCreated(Err("conflict".into())));
        assert!(app.toast.is_some(), "a failed bookmark should warn");
    }

    #[tokio::test]
    async fn topics_prefetch_fills_cache_and_revisit_uses_it() {
        // tokio runtime needed: revisiting Topics now lazily spawns a prefs load.
        let mut app = test_app();
        app.screen = Screen::Topics(TopicsScreen::new());
        app.current_root = Some(RootKind::Topics);
        let epoch = app.topics_epoch.load(Ordering::SeqCst);

        // First warm-up page (not complete): cache grows, screen updates live.
        app.handle_bg_event(BgEvent::TopicsPrefetched {
            epoch,
            topics: vec![Topic {
                slug: "music".into(),
                post_count: 5,
            }],
            complete: false,
        });
        assert_eq!(app.topics_cache.len(), 1);
        assert!(!app.topics_complete);

        // Final page: completes the cache.
        app.handle_bg_event(BgEvent::TopicsPrefetched {
            epoch,
            topics: vec![Topic {
                slug: "linux".into(),
                post_count: 9,
            }],
            complete: true,
        });
        assert_eq!(app.topics_cache.len(), 2);
        assert!(app.topics_complete);

        // A stale page from a superseded run (wrong epoch) is ignored.
        app.handle_bg_event(BgEvent::TopicsPrefetched {
            epoch: epoch.wrapping_add(99),
            topics: vec![Topic {
                slug: "ghost".into(),
                post_count: 1,
            }],
            complete: false,
        });
        assert_eq!(
            app.topics_cache.len(),
            2,
            "stale-epoch page must be dropped"
        );

        // Revisiting topics fills the screen from the cache — no loading, no fetch.
        app.goto_root(RootKind::Topics);
        match &app.screen {
            Screen::Topics(s) => {
                assert!(!s.loading);
                assert!(s.complete);
                assert_eq!(s.items.len(), 2);
            }
            _ => panic!("expected the Topics screen"),
        }
    }

    #[test]
    fn coalesce_scroll_collapses_same_direction_runs() {
        use crossterm::event::{MouseEvent, MouseEventKind};
        let scroll = |kind| {
            Event::Mouse(MouseEvent {
                kind,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::empty(),
            })
        };
        let down = || scroll(MouseEventKind::ScrollDown);
        let up = || scroll(MouseEventKind::ScrollUp);
        let keyev = Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('j'),
            KeyModifiers::empty(),
        ));

        // Five wheel events from one physical notch collapse to a single move.
        assert_eq!(
            coalesce_scroll(vec![down(), down(), down(), down(), down()]).len(),
            1
        );

        // Direction changes are kept; a key breaks the run and passes through.
        let out = coalesce_scroll(vec![down(), down(), up(), up(), keyev, down()]);
        assert_eq!(out.len(), 4, "expected down, up, key, down");
    }

    // Shuffle mode ------------------------------------------------------------

    /// A test entry carrying a jukebox (audio) attachment.
    fn audio_entry(post_id: &str, url: &str) -> cs_api::Entry {
        let mut e = test_entry(post_id);
        e.attachments = vec![cs_api::Attachment::Audio {
            src: url.into(),
            origin: "youtube".into(),
            artist: "a".into(),
            title: "t".into(),
            genre: String::new(),
            cover: None,
        }];
        e
    }

    fn jukebox_track(url: &str) -> super::super::audio::JukeboxTrack {
        super::super::audio::JukeboxTrack {
            url: url.into(),
            artist: "a".into(),
            title: "t".into(),
        }
    }

    #[test]
    fn entry_pages_harvest_into_the_shuffle_pool() {
        let mut app = test_app();
        // Harvesting must work regardless of the active screen — pages are
        // scanned as they arrive, not when shuffle is enabled.
        app.handle_bg_event(BgEvent::FeedInitial(Ok((
            vec![
                audio_entry("p1", "https://youtu.be/one"),
                test_entry("p2"), // no attachment
            ],
            None,
        ))));
        assert_eq!(app.shuffle_pool.len(), 1);
        // A topic-feed page adds (and dedups against) the same pool.
        app.handle_bg_event(BgEvent::TopicFeedInitial {
            slug: "music".into(),
            result: Ok((
                vec![
                    audio_entry("p1", "https://youtu.be/one"), // already seen
                    audio_entry("p3", "https://youtu.be/two"),
                ],
                None,
            )),
        });
        assert_eq!(app.shuffle_pool.len(), 2);
    }

    #[tokio::test]
    async fn shuffle_toggle_without_mpv_warns_and_stays_off() {
        let mut app = test_app();
        app.screen = Screen::Feed(FeedScreen::new());
        app.current_root = Some(RootKind::Feed);
        app.mpv_available = Some(false);
        app.ytdlp_available = Some(false);
        app.handle_terminal_event(key_event(KeyCode::Char('S')))
            .await;
        assert!(!app.shuffle, "shuffle must not arm without a player");
        let text = render_to_string(&app);
        assert!(text.contains("mpv"), "missing-player toast: {text:?}");
    }

    #[tokio::test]
    async fn i_toggles_inline_images_and_forces_a_clear() {
        let mut app = test_app();
        app.screen = Screen::Feed(FeedScreen::new());
        app.current_root = Some(RootKind::Feed);
        assert!(app.images_on, "images start on");

        app.handle_terminal_event(key_event(KeyCode::Char('i')))
            .await;
        assert!(!app.images_on, "i turns images off");
        assert!(
            app.force_clear,
            "toggling forces a clear so mis-rendered garbage is wiped"
        );

        app.force_clear = false;
        app.handle_terminal_event(key_event(KeyCode::Char('i')))
            .await;
        assert!(app.images_on, "i turns images back on");
        assert!(app.force_clear, "re-enabling also forces a clear");
    }

    #[tokio::test]
    async fn i_is_ignored_while_a_text_field_is_focused() {
        // On a text-capturing screen `i` must reach the field, not toggle images.
        let mut app = test_app();
        assert!(app.screen.accepts_text_input(), "login captures text");
        app.handle_terminal_event(key_event(KeyCode::Char('i')))
            .await;
        assert!(app.images_on, "i typed into a field must not toggle images");
    }

    #[tokio::test]
    async fn shuffle_chains_when_a_track_ends_and_disarms_on_a_failed_start() {
        let mut app = test_app();
        app.screen = Screen::Feed(FeedScreen::new());
        app.current_root = Some(RootKind::Feed);
        // mpv "missing" makes the chained start_playback bail — observable
        // proof the chain reached the play step without spawning a real
        // process, and exercising the no-dead-armed-mode guard in one go.
        app.mpv_available = Some(false);
        // yt-dlp present: these tracks are YouTube links, which shuffle
        // only picks when they can play. mpv stubbed off is what stops it.
        app.ytdlp_available = Some(true);
        app.shuffle = true;
        app.shuffle_pool
            .add_tracks(vec![jukebox_track("https://youtu.be/next")]);
        let mut h = super::super::player::test_handle("https://youtu.be/current", 7);
        h.position_secs = 200.0; // played well past the suspect threshold
        app.now_playing = Some(h);

        app.handle_bg_event(BgEvent::PlaybackEnded { token: 7 });

        assert!(app.now_playing.is_none(), "ended track clears the bar");
        assert!(
            !app.shuffle,
            "a chain that cannot start playback must not stay armed"
        );
        let text = render_to_string(&app);
        assert!(
            text.contains("shuffle off"),
            "disarm reaches start_playback and is announced: {text:?}"
        );
    }

    #[test]
    fn shuffle_ignores_a_superseded_tracks_end() {
        let mut app = test_app();
        app.shuffle = true;
        app.shuffle_pool
            .add_tracks(vec![jukebox_track("https://youtu.be/next")]);
        app.now_playing = Some(super::super::player::test_handle("u", 9));
        // Token 8 is a previous track's exit racing in; the current track (9)
        // keeps playing and no advance happens.
        app.handle_bg_event(BgEvent::PlaybackEnded { token: 8 });
        assert!(app.now_playing.is_some(), "current track must survive");
    }

    #[tokio::test]
    async fn shuffle_gives_up_after_repeated_instant_failures() {
        let mut app = test_app();
        app.screen = Screen::Feed(FeedScreen::new());
        app.current_root = Some(RootKind::Feed);
        app.mpv_available = Some(false);
        app.ytdlp_available = Some(false);
        app.shuffle = true;
        app.shuffle_pool.add_tracks(vec![
            jukebox_track("https://youtu.be/a"),
            jukebox_track("https://youtu.be/b"),
        ]);
        for token in 1..=u64::from(SUSPECT_END_LIMIT) {
            // Re-arm by hand each round: with mpv stubbed out the chained
            // start_playback fails and disarms the mode (covered by its own
            // test), which would otherwise mask the breaker under test here.
            // The suspect counter survives, which is the part that matters.
            app.shuffle = true;
            // position_secs stays 0.0 and the handle is seconds old: the
            // track died before reporting progress — a suspect ending.
            app.now_playing = Some(super::super::player::test_handle("u", token));
            app.handle_bg_event(BgEvent::PlaybackEnded { token });
        }
        assert!(!app.shuffle, "breaker must trip after consecutive failures");
        let text = render_to_string(&app);
        assert!(text.contains("failing"), "breaker toast: {text:?}");
    }

    #[tokio::test]
    async fn shuffle_plays_on_refill_arrival_when_latched() {
        let mut app = test_app();
        app.screen = Screen::Feed(FeedScreen::new());
        app.current_root = Some(RootKind::Feed);
        app.mpv_available = Some(false);
        // yt-dlp present: these tracks are YouTube links, which shuffle
        // only picks when they can play. mpv stubbed off is what stops it.
        app.ytdlp_available = Some(true);
        app.shuffle = true;
        app.shuffle_pool.fetch_inflight = true;
        app.shuffle_pool.pending_play = true;

        app.handle_bg_event(BgEvent::ShuffleTracks {
            epoch: 0,
            result: Ok((
                vec![jukebox_track("https://youtu.be/found")],
                Some("c123".into()),
            )),
        });

        assert!(!app.shuffle_pool.pending_play, "latch consumed");
        assert_eq!(app.shuffle_pool.cursor.as_deref(), Some("c123"));
        let text = render_to_string(&app);
        assert!(
            text.contains("shuffle off"),
            "latch triggered playback (which then failed and disarmed, mpv \
             being stubbed out): {text:?}"
        );
    }

    #[test]
    fn shuffle_stale_refill_results_are_dropped() {
        let mut app = test_app();
        app.shuffle_pool.fetch_inflight = true;
        // The walk was superseded (logout, or shuffle toggled off) before its
        // result landed.
        app.shuffle_epoch.fetch_add(1, Ordering::SeqCst);
        app.handle_bg_event(BgEvent::ShuffleTracks {
            epoch: 0,
            result: Ok((
                vec![jukebox_track("https://youtu.be/stale")],
                Some("stale-cursor".into()),
            )),
        });
        assert_eq!(
            app.shuffle_pool.len(),
            0,
            "stale tracks must not repopulate the pool"
        );
        assert!(
            app.shuffle_pool.cursor.is_none(),
            "stale cursor must not install"
        );
    }

    #[test]
    fn toggling_shuffle_off_cancels_the_refill_walk() {
        let mut app = test_app();
        app.shuffle = true;
        app.shuffle_pool.fetch_inflight = true;
        let epoch_before = app.shuffle_epoch.load(Ordering::SeqCst);
        app.toggle_shuffle();
        assert!(!app.shuffle);
        assert!(
            !app.shuffle_pool.fetch_inflight,
            "the cancelled walk's flag must reset so re-enabling can refill"
        );
        assert!(
            app.shuffle_epoch.load(Ordering::SeqCst) > epoch_before,
            "the epoch bump is what invalidates the in-flight walk"
        );
    }

    #[test]
    fn play_history_push_dedupes_restarts_and_branches() {
        let mut app = test_app();
        app.push_play_history(jukebox_track("a"));
        app.push_play_history(jukebox_track("b"));
        app.push_play_history(jukebox_track("b")); // restart of the current track
        assert_eq!(app.play_history.len(), 2, "restart must not duplicate");
        assert_eq!(app.play_history_pos, 1);
        // Rewound to "a", then a new track: the forward branch ("b") is gone.
        app.play_history_pos = 0;
        app.push_play_history(jukebox_track("c"));
        let urls: Vec<_> = app.play_history.iter().map(|t| t.url.as_str()).collect();
        assert_eq!(urls, ["a", "c"]);
        assert_eq!(app.play_history_pos, 1);
    }

    #[test]
    fn prev_and_next_navigate_the_play_history() {
        let mut app = test_app();
        app.screen = Screen::Feed(FeedScreen::new());
        app.current_root = Some(RootKind::Feed);
        // With mpv stubbed out the nav playback bails, but the cursor logic —
        // what this test is about — still runs.
        app.mpv_available = Some(false);
        app.ytdlp_available = Some(false);
        app.play_history = vec![
            jukebox_track("https://youtu.be/a"),
            jukebox_track("https://youtu.be/b"),
            jukebox_track("https://youtu.be/c"),
        ];
        app.play_history_pos = 2;

        app.player_prev();
        assert_eq!(app.play_history_pos, 1);
        app.player_prev();
        assert_eq!(app.play_history_pos, 0);
        app.player_prev(); // at the oldest entry: stays put and warns
        assert_eq!(app.play_history_pos, 0);
        let text = render_to_string(&app);
        assert!(text.contains("no previous track"), "{text:?}");

        app.player_next(); // forward through history, not a random pick
        assert_eq!(app.play_history_pos, 1);
    }

    #[test]
    fn next_at_the_tip_picks_a_random_track_without_enabling_shuffle() {
        let mut app = test_app();
        app.screen = Screen::Feed(FeedScreen::new());
        app.current_root = Some(RootKind::Feed);
        app.mpv_available = Some(false);
        // yt-dlp present: these tracks are YouTube links, which shuffle
        // only picks when they can play. mpv stubbed off is what stops it.
        app.ytdlp_available = Some(true);
        app.shuffle_pool
            .add_tracks(vec![jukebox_track("https://youtu.be/other")]);
        app.now_playing = Some(super::super::player::test_handle("https://youtu.be/cur", 1));

        app.player_next();

        assert!(!app.shuffle, "a skip is not a mode change");
        // The pick reached start_playback, which bailed on the stubbed mpv.
        let text = render_to_string(&app);
        assert!(text.contains("mpv"), "skip reached the play step: {text:?}");
    }

    #[test]
    fn next_with_no_material_and_no_shuffle_points_at_shuffle() {
        let mut app = test_app();
        app.screen = Screen::Feed(FeedScreen::new());
        app.current_root = Some(RootKind::Feed);
        app.now_playing = Some(super::super::player::test_handle("https://youtu.be/cur", 1));
        app.player_next();
        let text = render_to_string(&app);
        assert!(text.contains("S starts shuffle"), "{text:?}");
    }

    #[test]
    fn natural_end_replays_forward_through_history_when_rewound() {
        let mut app = test_app();
        app.screen = Screen::Feed(FeedScreen::new());
        app.current_root = Some(RootKind::Feed);
        app.mpv_available = Some(false);
        app.ytdlp_available = Some(false);
        app.shuffle = true;
        app.play_history = vec![
            jukebox_track("https://youtu.be/a"),
            jukebox_track("https://youtu.be/b"),
        ];
        app.play_history_pos = 0; // rewound: "a" is playing, "b" is ahead
        let mut h = super::super::player::test_handle("https://youtu.be/a", 4);
        h.position_secs = 100.0; // a genuine full play, not a suspect end
        app.now_playing = Some(h);

        app.handle_bg_event(BgEvent::PlaybackEnded { token: 4 });

        assert_eq!(
            app.play_history_pos, 1,
            "mid-history end must replay forward, not pick randomly"
        );
    }

    #[test]
    fn armed_idle_shuffle_shows_the_search_bar() {
        let mut app = test_app();
        app.screen = Screen::Feed(FeedScreen::new());
        app.current_root = Some(RootKind::Feed);
        app.shuffle = true;
        app.shuffle_pool.pending_play = true;
        let text = render_to_string(&app);
        assert!(
            text.contains("finding a jukebox post"),
            "armed-idle shuffle must stay visible: {text:?}"
        );
    }

    #[test]
    fn shuffle_refill_error_disarms_an_idle_shuffle() {
        let mut app = test_app();
        app.screen = Screen::Feed(FeedScreen::new());
        app.current_root = Some(RootKind::Feed);
        app.shuffle = true;
        app.shuffle_pool.fetch_inflight = true;
        app.shuffle_pool.pending_play = true;
        app.handle_bg_event(BgEvent::ShuffleTracks {
            epoch: 0,
            result: Err("boom".into()),
        });
        assert!(
            !app.shuffle,
            "no music to deliver — mode must not stay armed"
        );
        assert!(!app.shuffle_pool.fetch_inflight);
        let text = render_to_string(&app);
        assert!(
            text.contains("shuffle off"),
            "the self-disarm must be announced, not just the fetch failure: {text:?}"
        );
    }

    // v0.8.4 write actions -----------------------------------------------------

    /// A cIRC screen already inside `slug`, holding `messages`.
    fn circ_room_screen(slug: &str, messages: Vec<CircMessage>) -> CircScreen {
        let mut s = CircScreen::new();
        s.apply_rooms(Ok(vec![CircRoom {
            id: format!("id-{slug}"),
            slug: slug.into(),
            name: String::new(),
            last_message_at: None,
            sort_order: 0,
            online_count: 0,
        }]));
        s.open_room(slug);
        s.apply_messages(slug, true, Ok((messages, None)));
        s
    }

    fn circ_message(id: &str, user: &str, content: &str) -> CircMessage {
        CircMessage {
            id: id.into(),
            user_id: format!("uid-{user}"),
            username: user.into(),
            is_chat_admin: false,
            content: content.into(),
            timestamp: 1,
            extras: cs_api::MessageExtras::default(),
        }
    }

    #[test]
    fn feed_e_and_f_route_to_an_edit_and_a_report() {
        let mut feed = FeedScreen::new();
        feed.apply_initial(Ok((vec![test_entry("p1")], None)));
        let mut screen = Screen::Feed(feed);

        assert_eq!(
            App::route_key(&mut screen, kev(KeyCode::Char('e'))),
            Action::EditEntry {
                post_id: "p1".into(),
                content: "hi".into(),
                title: None,
                topics: vec![],
                is_public: false,
                is_nsfw: false,
            }
        );

        // `F` only opens the reason prompt; the report goes on Enter.
        assert_eq!(
            App::route_key(&mut screen, kev(KeyCode::Char('F'))),
            Action::None
        );
        assert!(
            screen.accepts_text_input(),
            "an open reason prompt owns the printable keys"
        );
        assert_eq!(
            App::route_key(&mut screen, kev(KeyCode::Enter)),
            Action::FlagEntry {
                post_id: "p1".into(),
                // Blank is a legitimate report: the reason is optional.
                reason: None,
            }
        );
        assert!(!screen.accepts_text_input(), "the prompt closed on submit");
    }

    #[tokio::test]
    async fn esc_closes_a_flag_prompt_before_it_pops_the_screen() {
        let mut app = test_app();
        let mut feed = FeedScreen::new();
        feed.apply_initial(Ok((vec![test_entry("p1")], None)));
        app.push_screen(Screen::Feed(feed));

        app.handle_terminal_event(key_event(KeyCode::Char('F')))
            .await;
        assert!(app.screen.accepts_text_input(), "prompt open");
        app.handle_terminal_event(key_event(KeyCode::Esc)).await;
        assert!(
            matches!(app.screen, Screen::Feed(_)),
            "esc cancelled the report, it didn't pop the feed"
        );
        assert!(!app.screen.accepts_text_input(), "prompt closed");
    }

    #[test]
    fn a_repeat_report_reads_as_a_success_not_a_failure() {
        let mut app = test_app();
        app.screen = Screen::Feed(FeedScreen::new());
        app.current_root = Some(RootKind::Feed);

        app.handle_bg_event(BgEvent::Flagged(Ok(FlagResponse {
            flagged: true,
            already_flagged: false,
            flag_id: Some("f1".into()),
        })));
        let text = render_to_string(&app);
        assert!(text.contains("reported"), "{text:?}");
        assert!(!text.contains("already"), "a first report isn't a repeat");

        app.toast = None;
        app.handle_bg_event(BgEvent::Flagged(Ok(FlagResponse {
            flagged: true,
            already_flagged: true,
            flag_id: None,
        })));
        let text = render_to_string(&app);
        assert!(
            text.contains("already reported"),
            "a repeat is idempotent, not an error: {text:?}"
        );
    }

    #[test]
    fn a_poke_result_clears_the_pending_marker_and_names_the_target() {
        let mut app = test_app();
        let mut profile = ProfileScreen::new_for("bob".into());
        profile.is_self = false;
        profile.poke_pending = true;
        app.screen = Screen::Profile(profile);

        app.handle_bg_event(BgEvent::Poked(Ok(PokeResponse {
            user_id: "u1".into(),
            username: "bob".into(),
            poked: true,
        })));

        let Screen::Profile(s) = &app.screen else {
            panic!("expected the profile screen");
        };
        assert!(!s.poke_pending, "the in-flight marker must clear");
        let text = render_to_string(&app);
        assert!(text.contains("poked @bob"), "{text:?}");
    }

    #[test]
    fn a_refused_circ_delete_says_which_refusal_it_was() {
        let api = |code| ApiError::Api {
            code,
            message: String::new(),
            status: ErrorCode::http_status(code),
        };
        assert_eq!(
            circ_delete_message_error(&api(ErrorCode::Conflict)).as_deref(),
            Some("already deleted")
        );
        assert_eq!(
            circ_delete_message_error(&api(ErrorCode::Forbidden)).as_deref(),
            Some("that isn't your message")
        );
        assert_eq!(
            circ_delete_message_error(&api(ErrorCode::NotFound)).as_deref(),
            Some("that message is gone")
        );
        assert!(
            circ_delete_message_error(&ApiError::Unauthorized).is_none(),
            "anything else falls back to the generic message"
        );
    }

    #[test]
    fn a_confirmed_circ_delete_tombstones_the_message_without_the_stream() {
        let mut app = test_app();
        app.screen = Screen::Circ(circ_room_screen(
            "general",
            vec![circ_message("m1", "neo", "regrettable")],
        ));
        app.current_root = Some(RootKind::Circ);

        app.handle_bg_event(BgEvent::CircMessageDeleted {
            room_id: "general".into(),
            message_id: "m1".into(),
            result: Ok(()),
            already_deleted: false,
        });

        let text = render_to_string(&app);
        assert!(!text.contains("regrettable"), "the body is gone: {text:?}");
        assert!(
            text.contains(super::super::chat::TOMBSTONE),
            "a tombstone replaces it: {text:?}"
        );
    }

    #[test]
    fn the_color_nicknames_setting_reaches_the_open_room() {
        let mut app = test_app();
        app.screen = Screen::Circ(circ_room_screen("general", Vec::new()));
        app.current_root = Some(RootKind::Circ);
        let Screen::Circ(s) = &app.screen else {
            unreachable!()
        };
        assert_eq!(s.nick_colors(), NickColors::Palette, "off by default");

        app.handle_bg_event(BgEvent::CircNickColors(true));
        let Screen::Circ(s) = &app.screen else {
            unreachable!()
        };
        assert_eq!(s.nick_colors(), NickColors::Website(app.color_mode));

        app.handle_bg_event(BgEvent::CircNickColors(false));
        let Screen::Circ(s) = &app.screen else {
            unreachable!()
        };
        assert_eq!(s.nick_colors(), NickColors::Palette);
    }

    #[test]
    fn the_stored_mute_list_hides_that_authors_messages() {
        let mut app = test_app();
        app.screen = Screen::Circ(circ_room_screen(
            "general",
            vec![
                circ_message("m1", "loud", "advert"),
                circ_message("m2", "neo", "keepme"),
            ],
        ));
        app.current_root = Some(RootKind::Circ);

        app.handle_bg_event(BgEvent::CircMutedUsers {
            room_id: "general".into(),
            usernames: vec!["loud".into()],
        });

        let text = render_to_string(&app);
        assert!(!text.contains("advert"), "muted author hidden: {text:?}");
        assert!(text.contains("keepme"), "everyone else still shows");

        // Nothing was discarded, so an unmute brings the history back.
        app.handle_bg_event(BgEvent::CircMutedUsers {
            room_id: "general".into(),
            usernames: vec![],
        });
        assert!(render_to_string(&app).contains("advert"));
    }

    #[tokio::test]
    async fn a_mute_command_shows_its_reply_and_re_reads_the_stored_list() {
        let mut app = test_app();
        app.screen = Screen::Circ(circ_room_screen("general", vec![]));
        app.current_root = Some(RootKind::Circ);

        app.handle_bg_event(BgEvent::CircMuted {
            room_id: "general".into(),
            result: Ok("muted @loud".into()),
        });

        let text = render_to_string(&app);
        assert!(text.contains("muted @loud"), "{text:?}");
    }

    #[test]
    fn live_circ_updates_land_only_for_the_current_stream_generation() {
        let mut app = test_app();
        app.screen = Screen::Circ(circ_room_screen("general", vec![]));
        app.current_root = Some(RootKind::Circ);
        let epoch = app.circ_stream_epoch.load(Ordering::SeqCst);

        app.handle_bg_event(BgEvent::CircLive {
            room_id: "general".into(),
            epoch,
            updates: vec![CircMessageUpdate::Full(circ_message("m1", "neo", "fresh"))],
        });
        assert!(render_to_string(&app).contains("fresh"));

        app.handle_bg_event(BgEvent::CircLive {
            room_id: "general".into(),
            epoch: epoch.wrapping_add(9),
            updates: vec![CircMessageUpdate::Full(circ_message("m2", "neo", "stale"))],
        });
        assert!(
            !render_to_string(&app).contains("stale"),
            "a superseded stream's events must be dropped"
        );
    }

    #[test]
    fn the_account_id_reaches_an_open_room_and_gates_the_action_keys() {
        let mut app = test_app();
        app.screen = Screen::Circ(circ_room_screen(
            "general",
            vec![circ_message("m1", "neo", "mine")],
        ));
        app.handle_bg_event(BgEvent::ViewerIdentity("uid-neo".into()));
        assert_eq!(app.viewer_user_id.as_deref(), Some("uid-neo"));

        let mut screen = std::mem::replace(&mut app.screen, Screen::Feed(FeedScreen::new()));
        assert_eq!(
            App::route_key(&mut screen, kev_ctrl(KeyCode::Char('a'))),
            Action::None,
            "Ctrl+A opens the message action menu"
        );
        assert_eq!(
            App::route_key(&mut screen, kev(KeyCode::Char('F'))),
            Action::None,
            "you can't report your own message, so F is not offered"
        );
        assert_eq!(
            App::route_key(&mut screen, kev(KeyCode::Char('d'))),
            Action::None,
            "d only arms the confirm"
        );
        assert_eq!(
            App::route_key(&mut screen, kev(KeyCode::Char('y'))),
            Action::CircDeleteMessage {
                room_id: "general".into(),
                message_id: "m1".into(),
            }
        );
    }

    #[test]
    fn m_in_the_action_menu_asks_the_shell_to_mute_the_author() {
        let mut screen = Screen::Circ(circ_room_screen(
            "general",
            vec![circ_message("m1", "loud", "advert")],
        ));
        assert_eq!(
            App::route_key(&mut screen, kev_ctrl(KeyCode::Char('a'))),
            Action::None
        );
        assert_eq!(
            App::route_key(&mut screen, kev(KeyCode::Char('m'))),
            Action::CircMuteUser {
                room_id: "general".into(),
                username: "loud".into(),
            }
        );
    }

    #[test]
    fn an_edited_entry_is_refreshed_in_place_on_the_open_post_detail() {
        // The PATCH answers with an id, so without the re-read the reader keeps
        // looking at the text they just replaced.
        let mut app = test_app();
        app.screen = Screen::PostDetail(PostDetailScreen::new(test_entry("p1")));

        let mut fresh = test_entry("p1");
        fresh.content = "the edited body".into();
        app.handle_bg_event(BgEvent::EntryRefreshed {
            post_id: "p1".into(),
            result: Ok(fresh),
        });

        let Screen::PostDetail(s) = &app.screen else {
            panic!("expected the post detail");
        };
        assert_eq!(s.entry.content, "the edited body");
    }

    #[test]
    fn a_refresh_for_a_different_post_is_ignored() {
        let mut app = test_app();
        app.screen = Screen::PostDetail(PostDetailScreen::new(test_entry("p1")));
        let mut other = test_entry("p2");
        other.content = "somebody else's edit".into();
        app.handle_bg_event(BgEvent::EntryRefreshed {
            post_id: "p2".into(),
            result: Ok(other),
        });
        let Screen::PostDetail(s) = &app.screen else {
            panic!("expected the post detail");
        };
        assert_eq!(s.entry.content, "hi", "the open post must not be clobbered");
    }

    #[tokio::test]
    async fn a_successful_entry_edit_folds_the_patch_in_before_the_re_read() {
        let mut app = test_app();
        app.screen = Screen::PostDetail(PostDetailScreen::new(test_entry("p1")));

        app.handle_bg_event(BgEvent::EntryEdited {
            form: 0,
            edit: Box::new(EntryEdit {
                content: Some("patched".into()),
                ..EntryEdit::default()
            }),
            result: Ok("p1".into()),
        });

        let Screen::PostDetail(s) = &app.screen else {
            panic!("expected the post detail");
        };
        assert_eq!(s.entry.content, "patched");
        assert!(
            s.entry.edited_at.is_some(),
            "the (edited) marker appears without a round trip"
        );
    }

    #[tokio::test]
    async fn a_successful_reply_edit_lands_on_the_open_thread() {
        let mut app = test_app();
        let mut detail = PostDetailScreen::new(test_entry("p1"));
        detail.apply_replies_initial(Ok((vec![test_reply("r1", "p1")], None)));
        app.screen = Screen::PostDetail(detail);

        app.handle_bg_event(BgEvent::ReplyEdited {
            form: 0,
            content: "reworded".into(),
            result: Ok("r1".into()),
        });

        let Screen::PostDetail(s) = &app.screen else {
            panic!("expected the post detail");
        };
        assert_eq!(s.replies[0].content, "reworded");
    }

    #[test]
    fn the_editor_hands_an_edit_body_to_the_compose_confirm_screen() {
        let mut app = test_app();
        app.screen = Screen::Feed(FeedScreen::new());
        let mut entry = test_entry("p1");
        entry.title = Some("Old title".into());
        entry.topics = vec!["music".into()];

        let mut ed = EditorScreen::new(
            EditorPurpose::EditBody {
                kind: ComposeKind::edit_entry(&entry),
            },
            &entry.content,
        );
        ed.paste(" + more");
        app.push_screen(Screen::Editor(ed));
        app.editor_save();

        let Screen::Compose(c) = &app.screen else {
            panic!("expected the compose confirm screen");
        };
        assert_eq!(c.content, "hi + more");
        assert_eq!(c.title_input, "Old title", "the snapshot prefills the form");
        assert_eq!(c.topics_input, "music");
        assert!(c.kind.is_edit());
        assert!(
            matches!(app.back_stack.last(), Some(Screen::Feed(_))),
            "esc from the confirm screen returns to the feed"
        );
    }

    // Published activity -------------------------------------------------------

    #[test]
    fn the_typing_publisher_posts_once_per_cadence_and_expires_on_silence() {
        let mut publisher = TypingPublisher::default();
        assert!(
            publisher.due("c1", Instant::now()),
            "the first keystroke publishes at once"
        );
        publisher.mark_sent("c1");
        publisher.touch();
        assert!(
            !publisher.due("c1", Instant::now()),
            "the next keystroke rides the flag already up"
        );
        assert!(
            publisher.due("c2", Instant::now()),
            "another conversation is always due"
        );
        assert!(publisher.published_on("c1"));
        assert!(!publisher.is_idle(Instant::now()));

        assert_eq!(publisher.take_published().as_deref(), Some("c1"));
        assert!(!publisher.published_on("c1"));
        assert!(
            publisher.is_idle(Instant::now()),
            "nothing published means nothing to keep alive"
        );
    }

    #[tokio::test]
    async fn a_count_issued_before_a_mark_read_cannot_restore_the_stale_badge() {
        // The resync goes out immediately now, so a poll already in flight can
        // answer after it with the pre-mark figure and flick the badge back for
        // a whole poll interval.
        let mut app = test_app();
        let stale = app.unread_epoch.load(Ordering::SeqCst);

        // The user clears their notifications: the badge drops locally, and the
        // corrective re-read supersedes anything already asked for.
        app.handle_bg_event(BgEvent::UnreadCount(stale, unread(0)));
        app.spawn_unread_count_resync();
        let fresh = app.unread_epoch.load(Ordering::SeqCst);
        assert_ne!(stale, fresh, "the re-read starts a new generation");

        // The poll issued before the mark now answers with the OLD figure.
        app.handle_bg_event(BgEvent::UnreadCount(stale, unread(9)));
        assert_eq!(
            app.unread_count.count, 0,
            "a superseded answer must be dropped, not painted over the cleared badge",
        );

        // The current generation still applies normally.
        app.handle_bg_event(BgEvent::UnreadCount(fresh, unread(3)));
        assert_eq!(app.unread_count.count, 3);
    }

    #[test]
    fn a_failed_typing_post_retries_on_cadence_not_on_every_tick() {
        // A failure clears `published`, because the flag is not live. Without a
        // record of the attempt that alone made `due` true again immediately,
        // so the 1s tick retried once a second against a server that had just
        // refused, or a network that was down.
        let mut publisher = TypingPublisher::default();
        publisher.mark_sent("c1");
        // What the failure handler does.
        publisher.published = None;

        assert!(
            !publisher.due("c1", Instant::now()),
            "a just-failed conversation must wait out the cadence",
        );
        assert!(
            publisher.due("c1", Instant::now() + publisher.heartbeat()),
            "and become due again once it has",
        );
        assert!(
            publisher.due("c2", Instant::now()),
            "a different conversation is still due at once",
        );
    }

    #[tokio::test]
    async fn typing_into_a_conversation_publishes_the_flag_and_esc_withdraws_it() {
        let mut app = test_app();
        app.screen = Screen::Cmail(CmailScreen::for_open_conversation(test_conversation()));
        app.current_root = Some(RootKind::Cmail);

        app.handle_terminal_event(key_event(KeyCode::Char('c')))
            .await; // focus the composer
        app.handle_terminal_event(key_event(KeyCode::Char('h')))
            .await;
        assert!(
            app.typing.published_on("c1"),
            "a draft publishes the typing flag"
        );

        // The first Esc unfocuses the composer, which is the input going idle.
        app.handle_terminal_event(key_event(KeyCode::Esc)).await;
        assert!(
            !app.typing.published_on("c1"),
            "unfocusing withdraws it rather than letting it age out"
        );
    }

    #[tokio::test]
    async fn emptying_the_draft_withdraws_the_typing_flag() {
        let mut app = test_app();
        app.screen = Screen::Cmail(CmailScreen::for_open_conversation(test_conversation()));
        app.current_root = Some(RootKind::Cmail);

        app.handle_terminal_event(key_event(KeyCode::Char('c')))
            .await;
        app.handle_terminal_event(key_event(KeyCode::Char('h')))
            .await;
        assert!(app.typing.published_on("c1"));
        app.handle_terminal_event(key_event(KeyCode::Backspace))
            .await;
        assert!(
            !app.typing.published_on("c1"),
            "an empty draft is not composing"
        );
    }

    #[test]
    fn the_heartbeat_runs_for_a_toast_or_an_open_conversation() {
        let mut app = test_app();
        assert!(!app.needs_tick(), "an idle login screen needs no waking");
        app.toast = Some(Toast::rate_limited(5));
        assert!(app.needs_tick(), "the countdown animates");
        app.toast = None;
        app.screen = Screen::Cmail(CmailScreen::new());
        assert!(
            !app.needs_tick(),
            "the conversation list has no clock to keep"
        );
        app.screen = Screen::Cmail(CmailScreen::for_open_conversation(test_conversation()));
        assert!(
            app.needs_tick(),
            "an open thread re-evaluates the typing indicator every second"
        );
    }

    #[test]
    fn the_mute_family_is_recognised_in_a_typed_message() {
        assert!(is_mute_command("/mute @loud"));
        assert!(is_mute_command("  /unmute loud"));
        assert!(is_mute_command("/muted"));
        assert!(is_mute_command("/unmuteall"));
        assert!(!is_mute_command("/muteish thing"), "prefixes don't count");
        assert!(!is_mute_command("mute me"));
        assert!(!is_mute_command(""));
    }

    #[test]
    fn an_open_room_is_still_open_underneath_a_pushed_screen() {
        // Ctrl+F over a room doesn't take the user out of it, so quitting from
        // the search screen still has presence to withdraw.
        let mut app = test_app();
        app.push_screen(Screen::Circ(circ_room_screen("general", vec![])));
        assert_eq!(app.open_circ_room().as_deref(), Some("general"));
        app.push_screen(Screen::Search(SearchScreen::new()));
        assert_eq!(app.open_circ_room().as_deref(), Some("general"));
    }

    #[test]
    fn now_millis_is_a_plausible_epoch_stamp() {
        // Ms since 2020-01-01, so a seconds/millis mix-up is caught.
        assert!(now_millis() > 1_577_836_800_000);
    }

    // Unverified email ---------------------------------------------------------

    #[test]
    fn note_api_err_signals_an_unverified_email_rather_than_a_dead_session() {
        let (tx, mut rx) = bg_channel();
        let msg = note_api_err(
            &tx,
            ApiError::Api {
                code: ErrorCode::EmailNotVerified,
                message: String::new(),
                status: 403,
            },
        );
        assert!(msg.contains("verify"), "guidance preserved: {msg}");
        assert!(matches!(drain_signal(&mut rx), ApiSignal::EmailNotVerified));
    }

    #[test]
    fn an_unverified_email_keeps_the_session_and_offers_a_resend() {
        let mut app = test_app();
        app.screen = Screen::Feed(FeedScreen::new());
        app.current_root = Some(RootKind::Feed);
        app.offline = true;

        app.handle_api_signal(ApiSignal::EmailNotVerified);

        assert!(
            app.pending_logout.is_none(),
            "an unverified address is not an expired session"
        );
        assert!(app.email_unverified, "the resend chord is armed");
        assert!(!app.offline, "the server answered, so we're online");
        let text = render_to_string(&app);
        assert!(
            text.contains("ctrl+g"),
            "the toast names the way out: {text:?}"
        );

        // A call that gets through is what a verified address looks like.
        app.handle_api_signal(ApiSignal::Online);
        assert!(!app.email_unverified);
    }

    #[test]
    fn resending_a_verification_mail_reports_both_outcomes() {
        let mut app = test_app();
        app.screen = Screen::Feed(FeedScreen::new());
        app.current_root = Some(RootKind::Feed);

        app.handle_bg_event(BgEvent::VerificationResent(Ok(true)));
        assert!(render_to_string(&app).contains("check your inbox"));

        app.toast = None;
        app.handle_bg_event(BgEvent::VerificationResent(Err("nope".into())));
        let text = render_to_string(&app);
        assert!(text.contains("resend failed"), "{text:?}");
    }

    #[test]
    fn a_search_post_check_reaches_the_open_search() {
        // Routed straight to the screen: delivering `SearchResults` here would
        // start the background reads, and the test client points at the real
        // API, which no test may reach.
        let mut app = test_app();
        let mut screen = SearchScreen::new();
        screen.apply_results(Ok(cs_api::SearchPreview {
            posts: vec![cs_api::PostHit {
                post_id: "p1".into(),
                author_username: "trinity".into(),
                content: "the hidden body".into(),
                ..cs_api::PostHit::default()
            }],
            ..cs_api::SearchPreview::default()
        }));
        app.push_screen(Screen::Search(screen));
        assert!(!render_to_string(&app).contains("the hidden body"));

        app.handle_bg_event(BgEvent::SearchPostChecked {
            post_id: "p1".into(),
            check: super::super::search::PostCheck::Warned("spiders".into()),
        });
        let text = render_to_string(&app);
        assert!(text.contains("CW: spiders"), "{text}");
        assert!(!text.contains("the hidden body"), "{text}");
    }

    #[test]
    fn a_found_update_reaches_the_menu_and_toasts() {
        let mut app = test_app();
        assert!(app.update_available.is_none());

        let release = crate::update::Release {
            version: "9.9.9".into(),
            url: "https://example.invalid/releases/tag/v9.9.9".into(),
        };
        app.handle_bg_event(BgEvent::UpdateAvailable {
            release: release.clone(),
            announce: true,
        });

        assert!(app.update_available.is_some(), "held for the menu entry");
        let text = render_to_string(&app);
        assert!(text.contains("9.9.9"), "version announced: {text:?}");

        // A version already mentioned goes to the menu without toasting again.
        let mut quiet = test_app();
        quiet.handle_bg_event(BgEvent::UpdateAvailable {
            release,
            announce: false,
        });
        assert!(quiet.update_available.is_some());
        assert!(quiet.toast.is_none(), "no repeat announcement");
    }

    #[test]
    fn a_published_typing_flag_keeps_the_clock_running_under_another_screen() {
        // Regression: the tick was gated on the C-Mail conversation being the
        // VISIBLE screen, and the tick is the only thing that sends the DELETE.
        // Pushing search over an open conversation (Ctrl+F is global even inside
        // a text field) therefore stranded "…is typing" on the other person's
        // screen until it aged out.
        let mut app = test_app();
        app.screen = Screen::Search(SearchScreen::new());
        assert!(!app.needs_tick(), "nothing to drive yet");

        app.typing.published = Some(("c1".into(), Instant::now()));
        assert!(
            app.needs_tick(),
            "a flag we are publishing must be withdrawable from any screen",
        );
    }

    #[tokio::test]
    async fn leaving_a_section_tears_down_the_conversations_live_tasks() {
        // Regression: goto_root sent the polite leave-DELETE but left the
        // stream generations alone, so a section's background tasks sailed past
        // their epoch guard and kept running for something already closed.
        //
        // The cIRC half of this deliberately changed in Phase 4: an open room
        // is now *parked* rather than left, so its tasks are meant to survive a
        // tab switch. The three tests below cover what replaced it.
        let mut app = test_app();
        let cmail_before = app.cmail_stream_epoch.load(Ordering::SeqCst);

        app.goto_root(RootKind::Feed);

        assert!(
            app.cmail_stream_epoch.load(Ordering::SeqCst) > cmail_before,
            "the conversation's poll and streams must be invalidated on the way out",
        );
    }

    fn app_in_a_room() -> App {
        let mut app = test_app();
        let mut circ = CircScreen::new();
        circ.apply_rooms(Ok(vec![cs_api::CircRoom {
            slug: "general".into(),
            ..Default::default()
        }]));
        circ.open_room("general");
        app.screen = Screen::Circ(circ);
        app
    }

    #[tokio::test]
    async fn an_over_long_circ_draft_pops_a_warning_instead_of_failing_to_send() {
        // Before this, the draft went out, the API crate refused it, and it sat
        // in the outgoing strip as a failed send offering a retry that could
        // never succeed.
        let mut app = app_in_a_room();
        let draft = "x".repeat(cs_api::MAX_MESSAGE_LEN + 1);
        if let Screen::Circ(s) = &mut app.screen {
            s.set_draft_and_focus(draft.clone());
        }
        app.handle_terminal_event(key_event(KeyCode::Enter)).await;

        let toast = format!("{:?}", app.toast);
        assert!(toast.contains("Warning"), "a warning toast pops: {toast}");
        assert!(toast.contains("2049 of 2048 characters"), "{toast}");
        let Screen::Circ(s) = &app.screen else {
            panic!("still in the room");
        };
        assert_eq!(
            s.draft_for_test(),
            draft,
            "the draft is kept to be cut down"
        );
    }

    #[tokio::test]
    async fn a_picture_we_hold_opens_in_the_modal_rather_than_the_browser() {
        // Without a picker there is nothing to draw, so this must still fall
        // through to the browser: that is the behaviour every terminal without
        // graphics keeps.
        let app = test_app();
        assert!(app.picker.is_none(), "precondition: no graphics in tests");
        assert!(
            app.held_image_bytes("https://cdn.example/pic.png")
                .is_none(),
            "nothing is offered to the modal when we could not draw it",
        );
    }

    #[tokio::test]
    async fn esc_closes_the_image_modal_without_leaving_the_room() {
        // The bug an adversarial review found: the modal check sat below Esc,
        // the section nav, Ctrl+F and the player keys, so Esc closed nothing,
        // left the room, wiped the composer draft and left the picture painted
        // over the room list. The old test passed only because it used `q` on
        // the Feed, the one case the ordering happened to get right.
        let mut app = app_in_a_room();
        if let Screen::Circ(s) = &mut app.screen {
            s.set_draft_and_focus("half a message".into());
        }
        app.live_circ_room = Some("general".into());
        app.image_modal = Some(("u".into(), vec![1]));

        app.handle_terminal_event(Event::Key(event::KeyEvent::from(KeyCode::Esc)))
            .await;

        assert!(app.image_modal.is_none(), "the picture closed");
        assert!(
            matches!(&app.screen, Screen::Circ(s) if s.open_room_id() == Some("general")),
            "and the reader is still in the room",
        );
        assert!(
            app.live_circ_room.is_some(),
            "so the room was not left behind the picture",
        );
    }

    #[tokio::test]
    async fn an_arrow_does_not_change_tab_underneath_the_image_modal() {
        // The same ordering bug via the section navigation.
        let mut app = app_in_a_room();
        app.current_root = Some(RootKind::Circ);
        app.image_modal = Some(("u".into(), vec![1]));

        app.handle_terminal_event(Event::Key(event::KeyEvent::from(KeyCode::Right)))
            .await;

        assert!(app.image_modal.is_none());
        assert_eq!(
            app.current_root,
            Some(RootKind::Circ),
            "the key closed the picture and did nothing else",
        );
    }

    #[tokio::test]
    async fn any_key_closes_the_image_modal_and_forces_a_repaint() {
        // The picture is painted in pixels over the cells, and ratatui only
        // repaints cells it believes changed, so closing has to force a clear
        // or the image stays on screen over the frame beneath it.
        let mut app = test_app();
        app.image_modal = Some(("u".into(), vec![1, 2, 3]));
        app.force_clear = false;

        app.handle_terminal_event(Event::Key(event::KeyEvent::from(KeyCode::Char('j'))))
            .await;

        assert!(app.image_modal.is_none(), "the modal closed");
        assert!(app.force_clear, "and the frame underneath is redrawn");
    }

    #[tokio::test]
    async fn closing_the_menu_over_inline_images_repaints_the_frame() {
        // The reported bug: the feed draws an image behind where the Esc menu
        // opens, and closing the menu left half of it painted over the image,
        // because ratatui never repaints the cells an image occupies.
        let mut app = test_app();
        let mut feed = FeedScreen::new();
        feed.apply_initial(Ok((vec![], None)));
        app.screen = Screen::Feed(feed);
        app.current_root = Some(RootKind::Feed);
        app.set_image_picker(Some(ratatui_image::picker::Picker::halfblocks()));
        let area = Rect::new(0, 0, 80, 24);

        app.handle_terminal_event(key_event(KeyCode::Esc)).await;
        assert!(app.menu.is_some(), "Esc opens the menu");
        app.force_clear = false;
        app.note_overlays(area);
        assert!(
            !app.force_clear,
            "opening needs no repaint: the card covers"
        );

        app.handle_terminal_event(key_event(KeyCode::Esc)).await;
        assert!(app.menu.is_none(), "Esc closes it again");
        app.note_overlays(area);
        assert!(app.force_clear, "the cells it covered are redrawn");

        // Nothing covered any more, so the next frame costs no clear.
        app.force_clear = false;
        app.note_overlays(area);
        assert!(!app.force_clear);
    }

    #[test]
    fn a_repaint_is_spent_only_where_the_diff_can_miss_cells() {
        let card = Rect::new(10, 5, 40, 10);
        let closed: [Rect; 0] = [];
        // Uncovered, over pixel images or links: the diff skips those cells.
        assert!(overlay_needs_repaint(&[card], &closed, true, false));
        assert!(
            overlay_needs_repaint(&[card], &closed, false, true),
            "an OSC 8 link keeps its tail in skipped cells too"
        );
        // Neither in use (no graphics, links off, or halfblocks, which are
        // ordinary cells): a clear would only be flicker.
        assert!(!overlay_needs_repaint(&[card], &closed, false, false));
        // Still covered, or only just opened: nothing to repaint.
        assert!(!overlay_needs_repaint(&[card], &[card], true, true));
        assert!(!overlay_needs_repaint(&closed, &[card], true, true));
        // A toast that shrinks uncovers a column.
        let smaller = Rect::new(11, 5, 39, 10);
        assert!(overlay_needs_repaint(&[card], &[smaller], true, false));
    }

    #[test]
    fn halfblocks_images_are_not_pixel_images() {
        // Most terminals without graphics fall back to halfblocks, which draw
        // ordinary cells; with links off, closing the menu clears nothing.
        let mut app = test_app();
        assert!(!app.draws_pixel_images(), "no picker at all");
        app.set_image_picker(Some(ratatui_image::picker::Picker::halfblocks()));
        assert!(!app.draws_pixel_images());
    }

    #[test]
    fn a_toast_that_expires_over_inline_images_repaints_the_frame() {
        let mut app = test_app();
        app.set_image_picker(Some(ratatui_image::picker::Picker::halfblocks()));
        let area = Rect::new(0, 0, 80, 24);
        app.toast = Some(Toast::confirmation("bookmarked"));
        app.note_overlays(area);
        app.force_clear = false;

        app.toast = None;
        app.note_overlays(area);
        assert!(app.force_clear);
    }

    #[tokio::test]
    async fn a_key_that_closes_the_modal_does_nothing_else() {
        // The keystroke means "close this". Letting it also reach the screen
        // would delete a post or send a message the reader never intended.
        let mut app = test_app();
        let mut feed = FeedScreen::new();
        feed.apply_initial(Ok((vec![], None)));
        app.screen = Screen::Feed(feed);
        app.image_modal = Some(("u".into(), vec![1]));
        // `q` quits from the feed; if the modal leaked the key through, this
        // would end the session instead of closing a picture.
        app.handle_terminal_event(Event::Key(event::KeyEvent::from(KeyCode::Char('q'))))
            .await;

        assert!(app.image_modal.is_none(), "the modal closed");
        assert!(
            !app.should_quit,
            "and the key that closed it did nothing else",
        );
    }

    #[tokio::test]
    async fn a_deep_link_waits_for_the_room_list_then_opens_the_room() {
        // On a cold jump the list is not loaded yet, so the slug has to be
        // stashed and consumed when it arrives rather than dropped.
        let mut app = test_app();
        app.current_root = Some(RootKind::Notifications);
        app.circ_deep_link("general".into());
        assert_eq!(app.pending_circ_room.as_deref(), Some("general"));

        app.handle_bg_event(BgEvent::CircRooms(Ok(vec![cs_api::CircRoom {
            slug: "general".into(),
            ..Default::default()
        }])));

        assert!(app.pending_circ_room.is_none(), "the link was consumed");
        assert_eq!(app.live_circ_room.as_deref(), Some("general"));
    }

    #[tokio::test]
    async fn a_deep_link_to_a_room_that_is_not_listed_leaves_the_reader_on_the_list() {
        let mut app = test_app();
        app.circ_deep_link("ghost".into());
        app.handle_bg_event(BgEvent::CircRooms(Ok(vec![cs_api::CircRoom {
            slug: "general".into(),
            ..Default::default()
        }])));
        assert!(
            app.live_circ_room.is_none(),
            "no such room, so nothing is opened and the room list stands",
        );
    }

    #[tokio::test]
    async fn an_unresolvable_deep_link_disarms_itself() {
        // Left armed, a link to a room that no longer exists fired on any later
        // room-list load for the rest of the session, yanking the reader into a
        // room they never asked for.
        let mut app = test_app();
        app.current_root = Some(RootKind::Notifications);
        app.circ_deep_link("ghost".into());
        app.handle_bg_event(BgEvent::CircRooms(Ok(vec![cs_api::CircRoom {
            slug: "general".into(),
            ..Default::default()
        }])));
        assert!(app.pending_circ_room.is_none(), "the link disarmed");
        assert!(app.circ_return_to.is_none(), "and so did its origin");
    }

    #[tokio::test]
    async fn reaching_circ_through_the_tab_bar_forgets_a_stale_deep_link_origin() {
        // Otherwise a later Esc from an unrelated room teleports the reader to
        // whatever tab a long-forgotten notification came from.
        let mut app = test_app();
        app.circ_return_to = Some(RootKind::Notifications);
        app.goto_root(RootKind::Circ);
        assert!(app.circ_return_to.is_none());
    }

    #[tokio::test]
    async fn a_deep_link_remembers_where_it_came_from() {
        let mut app = test_app();
        app.current_root = Some(RootKind::Notifications);
        app.circ_deep_link("general".into());
        assert_eq!(
            app.circ_return_to,
            Some(RootKind::Notifications),
            "Esc from a deep-linked room goes back to the notification, not to \
             a room list the reader never saw",
        );
    }

    #[tokio::test]
    async fn a_parked_room_counts_unread_and_the_badge_clears_on_return() {
        let mut app = app_in_a_room();
        app.goto_root(RootKind::Feed);

        // A message arrives while the reader is on the Feed.
        let epoch = app.circ_stream_epoch.load(Ordering::SeqCst);
        app.handle_bg_event(BgEvent::CircLive {
            room_id: "general".into(),
            epoch,
            updates: vec![cs_api::CircMessageUpdate::Full(cs_api::CircMessage {
                id: "m1".into(),
                username: "trinity".into(),
                content: "you around?".into(),
                timestamp: 1,
                ..Default::default()
            })],
        });

        assert_eq!(app.circ_unread, 1, "the badge counts what was missed");
        assert!(
            app.parked_circ
                .as_ref()
                .is_some_and(|s| !s.render_probe_is_empty()),
            "and the message really landed in the parked room, not nowhere",
        );

        app.goto_root(RootKind::Circ);
        assert_eq!(app.circ_unread, 0, "coming back clears it");
        assert!(app.parked_circ.is_none(), "and the room is on screen again");
    }

    #[tokio::test]
    async fn a_room_under_a_pushed_screen_is_not_leaked_on_a_tab_switch() {
        // `p` on a message pushes a profile over the room, so the CircScreen
        // moves into the back stack. `goto_root` only looked at `self.screen`,
        // then cleared the back stack - dropping the only CircScreen while its
        // five tasks kept running and its presence kept being published.
        let mut app = app_in_a_room();
        app.live_circ_room = Some("general".into());
        // Any pushed screen does; a profile is the real case (`p` on a
        // message), and the Feed is the cheapest to build.
        let covered = std::mem::replace(&mut app.screen, Screen::Feed(FeedScreen::new()));
        app.back_stack.push(covered);

        app.goto_root(RootKind::Feed);

        assert!(
            app.parked_circ.is_some(),
            "the covered room is parked, not dropped",
        );
        assert_eq!(
            app.live_circ_room.as_deref(),
            Some("general"),
            "and it is still ours, so its tasks are still wanted",
        );
    }

    #[tokio::test]
    async fn a_live_event_reaches_a_room_under_a_pushed_screen() {
        // Pre-existing, but Task 2.5 made it matter: the poll that used to heal
        // this within 3s now backs off to 45s while the stream keeps stamping
        // liveness, so dropped events are not replaced for the better part of a
        // minute.
        let mut app = app_in_a_room();
        // Any pushed screen does; a profile is the real case (`p` on a
        // message), and the Feed is the cheapest to build.
        let covered = std::mem::replace(&mut app.screen, Screen::Feed(FeedScreen::new()));
        app.back_stack.push(covered);

        let epoch = app.circ_stream_epoch.load(Ordering::SeqCst);
        app.handle_bg_event(BgEvent::CircLive {
            room_id: "general".into(),
            epoch,
            updates: vec![cs_api::CircMessageUpdate::Full(cs_api::CircMessage {
                id: "m1".into(),
                username: "trinity".into(),
                content: "you around?".into(),
                timestamp: 1,
                ..Default::default()
            })],
        });

        let landed = app
            .back_stack
            .iter()
            .any(|s| matches!(s, Screen::Circ(c) if !c.render_probe_is_empty()));
        assert!(landed, "the message reached the covered room");
    }

    #[tokio::test]
    async fn leaving_the_circ_tab_parks_an_open_room_instead_of_ending_it() {
        let mut app = app_in_a_room();
        let epoch_before = app.circ_stream_epoch.load(Ordering::SeqCst);

        app.goto_root(RootKind::Feed);

        assert!(
            app.parked_circ.is_some(),
            "the room keeps its history, draft and caches for the return trip",
        );
        assert_eq!(
            app.circ_stream_epoch.load(Ordering::SeqCst),
            epoch_before,
            "and its streams and heartbeat must NOT be invalidated: the reader \
             is still in the room, just not looking at it",
        );
    }

    #[tokio::test]
    async fn pressing_the_circ_key_while_in_a_room_really_leaves_it() {
        // The documented escape hatch back to the room list. Found in review:
        // parking made this drop the screen while leaving the room's streams,
        // heartbeat and presence running for a room with no way back to it.
        let mut app = app_in_a_room();
        app.live_circ_room = Some("general".into());
        let epoch_before = app.circ_stream_epoch.load(Ordering::SeqCst);

        app.goto_root(RootKind::Circ);

        assert!(
            app.circ_stream_epoch.load(Ordering::SeqCst) > epoch_before,
            "the room's tasks must stop: it is gone from the screen for good",
        );
        assert!(app.live_circ_room.is_none(), "and it is no longer ours");
        assert!(app.parked_circ.is_none());
        assert!(
            matches!(&app.screen, Screen::Circ(s) if s.open_room_id().is_none()),
            "landing on the room list is the point of the escape hatch",
        );
    }

    #[tokio::test]
    async fn leaving_the_circ_tab_from_the_room_list_ends_it() {
        // Nothing worth keeping alive, so this still tears down.
        let mut app = test_app();
        app.screen = Screen::Circ(CircScreen::new());
        let epoch_before = app.circ_stream_epoch.load(Ordering::SeqCst);

        app.goto_root(RootKind::Feed);

        assert!(app.parked_circ.is_none());
        assert!(app.circ_stream_epoch.load(Ordering::SeqCst) > epoch_before);
    }

    #[tokio::test]
    async fn really_leaving_a_room_still_invalidates_its_heartbeat() {
        // The bug this file has protected against since: without the epoch bump
        // the presence heartbeat announces the reader straight back into a room
        // they actually left, for the rest of the session. Parking must not
        // have weakened that.
        let mut app = app_in_a_room();
        app.goto_root(RootKind::Feed);
        let parked_epoch = app.circ_stream_epoch.load(Ordering::SeqCst);

        app.drop_parked_circ();

        assert!(app.parked_circ.is_none());
        assert!(
            app.circ_stream_epoch.load(Ordering::SeqCst) > parked_epoch,
            "leaving the room for real must still stop its heartbeat",
        );
    }

    // v0.8.6 unread badge --------------------------------------------------

    /// A notifications screen sitting on `count` unread, as the tab bar sees it.
    fn notifications_app(count: UnreadCount) -> App {
        let mut app = test_app();
        app.screen = Screen::Notifications(NotificationsScreen::new());
        app.current_root = Some(RootKind::Notifications);
        app.unread_count = count;
        app
    }

    #[test]
    fn the_unread_badge_shows_the_number_while_the_count_is_exact() {
        let app = notifications_app(unread(7));
        let text = render_to_string(&app);
        assert!(
            text.contains("(7)"),
            "badge missing from the tab bar: {text:?}"
        );
    }

    #[test]
    fn the_unread_badge_reads_99_plus_once_the_server_caps_the_count() {
        // § Unread Count: past 100 unread the server counts only the 100 most
        // recent, so printing `count` would tell the reader they have exactly
        // 100 when the truth is "at least that many". The spec asks for "99+".
        let app = notifications_app(capped_unread());
        let text = render_to_string(&app);
        assert!(text.contains("(99+)"), "capped badge missing: {text:?}");
        assert!(
            !text.contains("(100)"),
            "a capped count must never be shown as a number: {text:?}"
        );
    }

    #[test]
    fn nothing_unread_draws_no_badge_at_all() {
        let app = notifications_app(UnreadCount::default());
        let text = render_to_string(&app);
        assert!(
            !text.contains("(0)"),
            "an empty inbox needs no badge: {text:?}"
        );
    }

    #[tokio::test]
    async fn marking_everything_read_clears_the_cap_along_with_the_count() {
        // Zeroing the number but leaving `exact: false` behind would paint
        // "99+" over an inbox the reader has just cleared.
        let mut app = notifications_app(capped_unread());
        app.handle_terminal_event(key_event(KeyCode::Char('M')))
            .await;
        assert_eq!(app.unread_count.count, 0);
        assert!(app.unread_count.exact, "the cap must go with the count");
        let text = render_to_string(&app);
        assert!(
            !text.contains("99+"),
            "stale cap survived mark-all: {text:?}"
        );
    }

    // v0.8.6 notification paging -------------------------------------------

    #[tokio::test]
    async fn an_empty_notifications_page_with_a_cursor_is_chased_by_the_shell() {
        // § List Notifications filters muted and switched-off types out of a
        // page after taking it, so a page can land empty with plenty behind it.
        // An empty list has no last row to scroll off, so if the shell doesn't
        // fetch the next page nothing ever will and the inbox reads as empty.
        let mut app = notifications_app(unread(5));
        app.handle_bg_event(BgEvent::NotificationsInitial(
            app.notifications_epoch.load(Ordering::SeqCst),
            Ok((vec![], Some("c1".into()))),
        ));
        let Screen::Notifications(s) = &app.screen else {
            panic!("expected Notifications");
        };
        assert!(
            s.list.loading,
            "the screen is waiting on the page it asked the shell for"
        );
        let text = render_to_string(&app);
        assert!(
            !text.contains("no notifications"),
            "a filtered page is not an empty inbox: {text:?}"
        );
    }

    #[tokio::test]
    async fn the_shell_chases_a_page_the_screen_hands_back_and_nothing_else() {
        let mut app = notifications_app(unread(5));
        assert!(
            app.chase_notifications_page(Some("c1".into())),
            "a returned cursor must be fetched, not dropped"
        );
        assert!(
            !app.chase_notifications_page(None),
            "a page that moved the list on needs no follow-up"
        );
    }

    #[tokio::test]
    async fn a_page_from_a_superseded_notifications_query_is_dropped() {
        // v0.8.6 filters muted types server-side, so a page can land empty and
        // the shell chases the next one. That chase is still in flight exactly
        // when the reader reaches for the filter keys. Without a generation
        // check the late page appends rows the new filter excludes and restores
        // the OLD query's cursor, sending every later page down the wrong query.
        let mut app = notifications_app(unread(5));
        let stale = app.notifications_epoch.load(Ordering::SeqCst);

        // A new query starts, which supersedes anything already in flight.
        app.spawn_notifications_initial(NotificationsFilter::All, Vec::new());
        assert_ne!(stale, app.notifications_epoch.load(Ordering::SeqCst));

        app.handle_bg_event(BgEvent::NotificationsMore(
            stale,
            Ok((
                vec![test_notification("from-old-filter")],
                Some("old-cursor".into()),
            )),
        ));

        let Screen::Notifications(s) = &app.screen else {
            panic!("expected Notifications");
        };
        assert!(
            s.list.items.is_empty(),
            "a page from the superseded query must not be shown: {:?}",
            s.list.items.len(),
        );
        assert_eq!(
            s.list.next_cursor, None,
            "and it must not overwrite the live cursor",
        );
    }

    #[test]
    fn a_notifications_page_that_added_rows_ends_the_chase() {
        let mut app = notifications_app(unread(5));
        // Same shape as the empty page above, but this one carried a row, so
        // the reader can scroll and ask for the next page themselves.
        app.handle_bg_event(BgEvent::NotificationsInitial(
            app.notifications_epoch.load(Ordering::SeqCst),
            Ok((vec![test_notification("n1")], Some("c1".into()))),
        ));
        let Screen::Notifications(s) = &app.screen else {
            panic!("expected Notifications");
        };
        assert!(!s.list.loading, "no follow-up fetch was needed");
        assert_eq!(s.list.items.len(), 1);
    }

    // v0.8.6 notification actors --------------------------------------------

    /// A notification from a real user, with nothing to read behind it.
    fn actor_notification(id: &str, kind: NotificationType, actor: &str) -> Notification {
        let mut n = test_notification(id);
        n.kind = kind;
        n.actor_username = Some(actor.to_string());
        n
    }

    #[test]
    fn enter_on_a_notification_with_no_target_opens_the_actors_profile() {
        let mut screen = NotificationsScreen::new();
        let _ = screen.apply_initial(Ok((
            vec![actor_notification(
                "n1",
                NotificationType::GraffitiMention,
                "trinity",
            )],
            None,
        )));
        let mut screen = Screen::Notifications(screen);
        assert_eq!(
            App::route_key(&mut screen, kev(KeyCode::Enter)),
            Action::ProfileOpenUser {
                username: "trinity".into()
            }
        );
    }

    #[test]
    fn enter_on_an_account_notification_opens_nothing() {
        // § Notification object gives `post_cooldown` the literal "system"
        // sender and says not to open a profile for it. Routed on the handle
        // alone, it would push a profile for a user who does not exist.
        let mut screen = NotificationsScreen::new();
        let _ = screen.apply_initial(Ok((
            vec![actor_notification(
                "n1",
                NotificationType::PostCooldown,
                "system",
            )],
            None,
        )));
        let mut screen = Screen::Notifications(screen);
        assert_eq!(
            App::route_key(&mut screen, kev(KeyCode::Enter)),
            Action::None
        );
    }

    // v0.8.6 guild apprenticeships ------------------------------------------

    fn test_guild(slug: &str, role: Option<cs_api::GuildRole>) -> Guild {
        Guild {
            id: format!("id-{slug}"),
            name: format!("Guild {slug}"),
            slug: slug.into(),
            member_count: 4,
            apprentice_count: 2,
            is_member: role.is_some(),
            role,
            ..Default::default()
        }
    }

    fn own_guild(slug: &str, role: cs_api::GuildRole) -> UserGuild {
        UserGuild {
            guild_id: format!("id-{slug}"),
            slug: slug.into(),
            name: format!("Guild {slug}"),
            role: Some(role),
            ..Default::default()
        }
    }

    /// A guild screen already showing `slug` with the viewer in `role`.
    fn guild_screen(slug: &str, role: Option<cs_api::GuildRole>) -> GuildScreen {
        let mut s = GuildScreen::new(slug.into());
        s.apply_guild(Ok(test_guild(slug, role)));
        s.apply_threads_initial(Ok((vec![], None)));
        s
    }

    #[test]
    fn p_then_y_on_an_apprenticeship_asks_for_the_badge_to_move() {
        let mut screen = Screen::Guild(guild_screen("owls", Some(cs_api::GuildRole::Apprentice)));
        assert_eq!(
            App::route_key(&mut screen, kev(KeyCode::Char('P'))),
            Action::None,
            "P only arms the confirm"
        );
        assert_eq!(
            App::route_key(&mut screen, kev(KeyCode::Char('y'))),
            Action::GuildPromote {
                slug: "owls".into()
            }
        );
    }

    #[tokio::test]
    async fn the_badge_key_reaches_the_guild_screen_while_a_track_is_playing() {
        // The player owns lowercase `p` on every screen that doesn't bind it,
        // and the guild screen is one of those, which is why the badge move is
        // on `P`. This is the check that the two never met.
        let mut app = test_app();
        app.screen = Screen::Guild(guild_screen("owls", Some(cs_api::GuildRole::Apprentice)));
        app.current_root = Some(RootKind::Guilds);
        app.now_playing = Some(super::super::player::test_handle("https://youtu.be/x", 1));

        app.handle_terminal_event(key_event(KeyCode::Char('P')))
            .await;

        let Screen::Guild(s) = &app.screen else {
            panic!("expected the guild screen");
        };
        assert_eq!(
            s.confirming,
            Some(super::super::guild_detail::GuildAction::Promote),
            "P must reach the screen, not the player"
        );
        assert!(app.now_playing.is_some(), "and the track keeps playing");
    }

    #[tokio::test]
    async fn a_badge_move_lands_on_the_open_guild_and_refreshes_the_cache() {
        let mut app = test_app();
        app.screen = Screen::Guild(guild_screen("owls", Some(cs_api::GuildRole::Apprentice)));
        app.current_root = Some(RootKind::Guilds);

        app.handle_bg_event(BgEvent::GuildPromoted {
            slug: "owls".into(),
            result: Ok(PromotedGuild {
                guild_id: "id-owls".into(),
                role: Some(cs_api::GuildRole::Member),
            }),
        });

        let Screen::Guild(s) = &app.screen else {
            panic!("expected the guild screen");
        };
        assert!(!s.action_pending, "the in-flight marker must clear");
        assert_eq!(
            s.guild.as_ref().and_then(|g| g.role),
            Some(cs_api::GuildRole::Member),
            "the badge moved onto this guild"
        );
        let text = render_to_string(&app);
        assert!(text.contains("profile badge"), "{text:?}");
    }

    #[tokio::test]
    async fn opening_a_guild_hands_it_the_cached_own_guilds() {
        // Without them the join prompt can only state the rule; with them it
        // can name the badge guild and count the apprenticeships, and refuse a
        // sixth without spending one of three joins a minute finding out.
        let mut app = test_app();
        app.own_guilds = Some(vec![own_guild("night-owls", cs_api::GuildRole::Member)]);
        let mut index = GuildsScreen::new();
        index.apply_initial(Ok((vec![test_guild("cats", None)], None)));
        app.screen = Screen::Guilds(index);
        app.current_root = Some(RootKind::Guilds);

        app.handle_terminal_event(key_event(KeyCode::Enter)).await;

        let Screen::Guild(s) = &app.screen else {
            panic!("enter on the index opens the guild");
        };
        assert_eq!(
            s.own_guilds.as_ref().map(Vec::len),
            Some(1),
            "the cache must travel with the screen"
        );

        // ...and a re-read is issued even though the cache was already warm.
        // It is only ever refreshed by this client's own join/leave/promote, so
        // a membership changed on the website would otherwise stay wrong for the
        // life of the process, with arm_join refusing a legal join on it.
        let fresh = vec![
            own_guild("night-owls", cs_api::GuildRole::Member),
            own_guild("deep-divers", cs_api::GuildRole::Apprentice),
        ];
        app.handle_bg_event(BgEvent::OwnGuilds(Ok(fresh)));
        assert_eq!(
            app.own_guilds.as_ref().map(Vec::len),
            Some(2),
            "the corrected list replaces the cache",
        );
        let Screen::Guild(s) = &app.screen else {
            panic!("still on the guild");
        };
        assert_eq!(
            s.own_guilds.as_ref().map(Vec::len),
            Some(2),
            "and reaches the screen already showing a prompt built from the old one",
        );
    }

    #[test]
    fn own_guilds_are_cached_and_reach_the_open_guild_screen() {
        let mut app = test_app();
        app.screen = Screen::Guild(guild_screen("cats", None));

        app.handle_bg_event(BgEvent::OwnGuilds(Ok(vec![
            own_guild("night-owls", cs_api::GuildRole::Founder),
            own_guild("deep-divers", cs_api::GuildRole::Apprentice),
        ])));

        assert_eq!(app.own_guilds.as_ref().map(Vec::len), Some(2));
        let Screen::Guild(s) = &app.screen else {
            panic!("expected the guild screen");
        };
        assert_eq!(s.own_guilds.as_ref().map(Vec::len), Some(2));
    }

    #[test]
    fn a_failed_own_guilds_read_leaves_the_cache_alone() {
        // The prompts work without it, so a failure is not worth a toast or a
        // cleared cache.
        let mut app = test_app();
        app.own_guilds = Some(vec![own_guild("night-owls", cs_api::GuildRole::Member)]);
        app.handle_bg_event(BgEvent::OwnGuilds(Err("offline".into())));
        assert_eq!(app.own_guilds.as_ref().map(Vec::len), Some(1));
        assert!(app.toast.is_none(), "an enrichment failure stays quiet");
    }

    // v0.8.6 profile guilds tab ---------------------------------------------

    #[test]
    fn a_profile_answer_for_someone_else_is_not_applied() {
        // Opened bob, stepped back to carol's before bob's follow landed:
        // carol must not get bob's follow id, or her `F` unfollows bob.
        let mut app = test_app();
        app.screen = Screen::Profile(ProfileScreen::new_for("carol".into()));
        app.handle_bg_event(BgEvent::ProfileFollowToggled {
            target: ProfileTarget::User("bob".into()),
            result: Ok(Some("follow-of-bob".into())),
        });
        app.handle_bg_event(BgEvent::ProfileGuilds {
            target: ProfileTarget::User("bob".into()),
            result: Ok(vec![own_guild("bobs-guild", cs_api::GuildRole::Member)]),
        });
        let Screen::Profile(s) = &app.screen else {
            panic!("expected the profile screen");
        };
        assert!(
            s.guilds.items.is_empty(),
            "bob's guilds stayed off carol's tab"
        );

        // Someone else's User never lands on your own profile either.
        let mut app = test_app();
        app.screen = Screen::Profile(ProfileScreen::new_own());
        app.handle_bg_event(BgEvent::ProfileUser {
            target: ProfileTarget::User("bob".into()),
            result: Ok(serde_json::from_str(r#"{"id":"uid-bob","username":"bob"}"#)
                .expect("a minimal user decodes")),
        });
        let Screen::Profile(s) = &app.screen else {
            panic!("expected the profile screen");
        };
        assert!(s.user.is_none(), "your own profile kept its place");
    }

    #[test]
    fn profile_matching_ignores_case_and_tells_own_from_others() {
        let bob = ProfileScreen::new_for("Bob".into());
        assert!(bob.shows(&ProfileTarget::User("bob".into())));
        assert!(!bob.shows(&ProfileTarget::User("carol".into())));
        assert!(!bob.shows(&ProfileTarget::Own));
        let own = ProfileScreen::new_own();
        assert!(own.shows(&ProfileTarget::Own));
        assert!(!own.shows(&ProfileTarget::User("bob".into())));
    }

    #[test]
    fn the_followers_tab_on_someone_else_waits_for_their_id() {
        // § List Followers defaults a missing userId to the caller's own, so
        // asking before bob's profile loaded showed your followers as his.
        let bob = ProfileTarget::User("bob".into());
        for tab in [ProfileTab::Followers, ProfileTab::Following] {
            assert!(tab_waits_for_user_id(tab, None, &bob), "{tab:?}");
            assert!(
                !tab_waits_for_user_id(tab, Some("uid-bob"), &bob),
                "{tab:?}"
            );
            // Your own lists are exactly what a missing id means.
            assert!(
                !tab_waits_for_user_id(tab, None, &ProfileTarget::Own),
                "{tab:?}"
            );
        }
        // Tabs keyed by username have nothing to wait for.
        assert!(!tab_waits_for_user_id(ProfileTab::Posts, None, &bob));
    }

    #[test]
    fn the_profile_guilds_tab_is_filled_by_its_own_event() {
        let mut app = test_app();
        let mut profile = ProfileScreen::new_for("bob".into());
        profile.tab = ProfileTab::Guilds;
        app.screen = Screen::Profile(profile);

        app.handle_bg_event(BgEvent::ProfileGuilds {
            target: ProfileTarget::User("bob".into()),
            result: Ok(vec![
                own_guild("night-owls", cs_api::GuildRole::Member),
                own_guild("deep-divers", cs_api::GuildRole::Apprentice),
            ]),
        });

        let Screen::Profile(s) = &app.screen else {
            panic!("expected the profile screen");
        };
        assert_eq!(s.guilds.items.len(), 2);
        assert!(
            s.guilds.next_cursor.is_none(),
            "§ List a User's Guilds never paginates, so no cursor may appear"
        );
        let text = render_to_string(&app);
        assert!(text.contains("apprentice"), "roles are shown: {text:?}");
    }

    #[test]
    fn enter_on_the_profile_guilds_tab_opens_that_guild() {
        let mut profile = ProfileScreen::new_for("bob".into());
        profile.tab = ProfileTab::Guilds;
        profile.apply_guilds(Ok(vec![own_guild("owls", cs_api::GuildRole::Member)]));
        let mut screen = Screen::Profile(profile);
        assert_eq!(
            App::route_key(&mut screen, kev(KeyCode::Enter)),
            Action::GuildOpen {
                slug: "owls".into()
            }
        );
    }

    #[tokio::test]
    async fn refreshing_someone_elses_followers_before_their_profile_loads_never_lists_yours() {
        let mut app = test_app();
        let mut profile = ProfileScreen::new_for("bob".into());
        profile.tab = ProfileTab::Followers;
        profile.loading_user = false; // the profile fetch failed
        app.screen = Screen::Profile(profile);

        app.handle_terminal_event(key_event(KeyCode::Char('r')))
            .await;

        let Screen::Profile(s) = &app.screen else {
            panic!("expected the profile screen");
        };
        assert!(
            s.loading_user,
            "the profile is re-read, and its arrival fetches the tab"
        );
    }

    #[tokio::test]
    async fn refreshing_the_profile_guilds_tab_clears_it_first() {
        let mut app = test_app();
        let mut profile = ProfileScreen::new_for("bob".into());
        profile.tab = ProfileTab::Guilds;
        profile.apply_guilds(Ok(vec![own_guild("owls", cs_api::GuildRole::Member)]));
        app.screen = Screen::Profile(profile);

        app.handle_terminal_event(key_event(KeyCode::Char('r')))
            .await;

        let Screen::Profile(s) = &app.screen else {
            panic!("expected the profile screen");
        };
        assert!(s.guilds.items.is_empty(), "the tab reloads from scratch");
        assert!(s.guilds.loading);
    }

    #[test]
    fn explicit_stop_turns_shuffle_off() {
        let mut app = test_app();
        app.screen = Screen::Feed(FeedScreen::new());
        app.current_root = Some(RootKind::Feed);
        app.shuffle = true;
        app.now_playing = Some(super::super::player::test_handle("u", 1));
        app.player_stop();
        assert!(app.now_playing.is_none());
        assert!(!app.shuffle, "stop means stop — no chained follow-up");
        let text = render_to_string(&app);
        assert!(text.contains("shuffle off"), "stop toast: {text:?}");
    }
}
