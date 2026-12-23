//! Notification types and endpoints (`/v1/notifications/*`, API v0.9.8
//! § Notifications).
use reqwest::Method;
use serde::{Deserialize, Deserializer};
use time::OffsetDateTime;

use crate::client::Client;
use crate::endpoint::EndpointKey;
use crate::error::Result;

const DEFAULT_PAGE_LIMIT: u32 = 20;
const MAX_PAGE_LIMIT: u32 = 50;

/// How many distinct values the `type=` filter takes (API v0.8.10 § List
/// Notifications: "1-30 distinct values; repeats are ignored").
///
/// v0.8.10 raised this from 20, but it is still short of the full type list, so
/// the spec is explicit that omitting the filter is the only way to ask for
/// every type. [`Client::list_notifications`] deduplicates and truncates to this
/// rather than letting the server reject a 31-value filter outright, which would
/// answer `400` and show the reader nothing at all.
pub const MAX_NOTIFICATION_TYPE_FILTERS: usize = 30;

/// The handle notifications about your own account carry instead of a real
/// actor (API v0.8.10 § Notification object).
///
/// The spec's instruction is blunt: do not try to open a profile for it. Match
/// on it through [`Notification::actor_profile`] rather than comparing strings
/// at each call site.
pub const SYSTEM_ACTOR: &str = "system";

/// How many `read-all` passes [`Client::mark_all_notifications_read`] will make
/// before giving up. The server marks up to 5,000 per call (API v0.8.10 § Mark
/// All as Read), so this covers a quarter of a million unread notifications:
/// far past any real inbox, and a bound means a server that never stops saying
/// `hasMore` cannot spin the loop forever.
const MAX_READ_ALL_PASSES: u32 = 50;

/// The documented notification types (API v0.8.10 § List Notifications), plus
/// `Unknown` for forward compatibility with future types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationType {
    Bookmark,
    Reply,
    ThreadReply,
    NewFollower,
    Unfollowed,
    NewPostFollowing,
    NewPostFriend,
    /// Someone poked you via `POST /v1/users/:username/poke`, which v0.8.4
    /// opened up to API clients (§ How notifications are generated). The poker
    /// is `actor_username`; the type carries no `metadata`.
    Poke,
    ChatMention,
    PostMention,
    ReplyMention,
    /// You were mentioned in graffiti (v0.8.6). The spec names the type in
    /// § List Notifications and nowhere else: graffiti has no API surface of
    /// its own, so there is no documented `metadata` shape and nothing for a
    /// client to open beyond the actor's profile.
    GraffitiMention,
    DmMessage,
    GuildNewThread,
    /// A message was posted in a guild's chat room (v0.8.10). Its `metadata`
    /// carries the chat keys (`roomSlug`, `roomName`, `messageContent`) rather
    /// than the guild-thread ones, so it points at a room, not a thread.
    GuildChatMessage,
    SupporterGranted,
    SupporterRemoved,
    HackerGranted,
    HackerRemoved,
    /// You were made a moderator (v0.8.6). One of the account notifications
    /// with no sender; `reason` explains what happened.
    ModeratorGranted,
    /// Your moderator role was taken away (v0.8.6). See `reason`.
    ModeratorRemoved,
    /// The set of things your moderator role lets you do changed (v0.8.10),
    /// without the role itself being granted or taken away. See `reason`.
    ModeratorPermissionsChanged,
    /// Your account was granted API access (v0.8.6). See `reason`.
    ApiAccessGranted,
    /// Your API access was taken away (v0.8.6). See `reason`. A client that
    /// gets this is about to start failing on every call, so it is worth
    /// surfacing loudly rather than filing quietly.
    ApiAccessRemoved,
    /// You were granted the ability to edit your entries and replies past the
    /// usual window (v0.8.10). See `reason`.
    EditAccessGranted,
    /// Your edit access was taken away (v0.8.10). See `reason`.
    EditAccessRemoved,
    ImagePermissionGranted,
    ImagePermissionRemoved,
    AttachmentPermissionGranted,
    AttachmentPermissionRemoved,
    SystemBan,
    /// A restriction on your account was lifted (v0.8.6). Carries the literal
    /// [`SYSTEM_ACTOR`] handle rather than omitting the actor the way
    /// `system_ban` does; `reason` explains what happened.
    SystemBanLifted,
    /// An entry you wrote was held back and saved as a private note instead
    /// (v0.8.6). Sent by [`SYSTEM_ACTOR`], with `reason` explaining the hold.
    /// It is about your own posting, so there is no other user to show.
    PostCooldown,
    /// You are approaching a posting limit (v0.8.6). Sent by [`SYSTEM_ACTOR`],
    /// with `reason` naming the limit. This is the server warning that its own
    /// budget is nearly spent, which is not something the client-side limiter
    /// in [`crate::EndpointKey`] can derive on its own.
    RateLimitWarning,
    /// Somebody sent you a gift (v0.8.10). The sender is `actor_username`.
    GiftReceived,
    /// A gift you sent was delivered (v0.8.10). The recipient is
    /// `actor_username`.
    GiftSent,
    /// An event you are attending has started (v0.9.8 § Event notifications),
    /// sent up to about a minute late. `metadata` carries `eventTitle`,
    /// `eventStartAt`, `postSlug` and `authorUsername`.
    EventStarting,
    /// Somebody said they will attend an event of yours, the first time they
    /// did (v0.9.8). The attendee is `actor_username`.
    EventAttending,
    /// An event you are attending moved to another future start (v0.9.8).
    /// `eventStartAt` is the new start.
    EventRescheduled,
    /// An event you were attending was removed, or its entry deleted, before
    /// it closed (v0.9.8). The entry may be gone, so the deep link can 404.
    EventCancelled,
    #[serde(other)]
    Unknown,
}

impl NotificationType {
    /// Stable wire form (matches spec's `type` filter values). Used for the
    /// `type=` query parameter when listing.
    #[must_use]
    pub fn wire(self) -> &'static str {
        match self {
            Self::Bookmark => "bookmark",
            Self::Reply => "reply",
            Self::ThreadReply => "thread_reply",
            Self::NewFollower => "new_follower",
            Self::Unfollowed => "unfollowed",
            Self::NewPostFollowing => "new_post_following",
            Self::NewPostFriend => "new_post_friend",
            Self::Poke => "poke",
            Self::ChatMention => "chat_mention",
            Self::PostMention => "post_mention",
            Self::ReplyMention => "reply_mention",
            Self::GraffitiMention => "graffiti_mention",
            Self::DmMessage => "dm_message",
            Self::GuildNewThread => "guild_new_thread",
            Self::GuildChatMessage => "guild_chat_message",
            Self::SupporterGranted => "supporter_granted",
            Self::SupporterRemoved => "supporter_removed",
            Self::HackerGranted => "hacker_granted",
            Self::HackerRemoved => "hacker_removed",
            Self::ModeratorGranted => "moderator_granted",
            Self::ModeratorRemoved => "moderator_removed",
            Self::ModeratorPermissionsChanged => "moderator_permissions_changed",
            Self::ApiAccessGranted => "api_access_granted",
            Self::ApiAccessRemoved => "api_access_removed",
            Self::EditAccessGranted => "edit_access_granted",
            Self::EditAccessRemoved => "edit_access_removed",
            Self::ImagePermissionGranted => "image_permission_granted",
            Self::ImagePermissionRemoved => "image_permission_removed",
            Self::AttachmentPermissionGranted => "attachment_permission_granted",
            Self::AttachmentPermissionRemoved => "attachment_permission_removed",
            Self::SystemBan => "system_ban",
            Self::SystemBanLifted => "system_ban_lifted",
            Self::PostCooldown => "post_cooldown",
            Self::RateLimitWarning => "rate_limit_warning",
            Self::GiftReceived => "gift_received",
            Self::GiftSent => "gift_sent",
            Self::EventStarting => "event_starting",
            Self::EventAttending => "event_attending",
            Self::EventRescheduled => "event_rescheduled",
            Self::EventCancelled => "event_cancelled",
            Self::Unknown => "unknown",
        }
    }
}

/// Type-dependent context attached to a notification (API v0.8.10
/// § Notification object). The server treats `metadata` as open-ended, so only
/// the commonly-used keys are modelled here; unknown keys are ignored.
///
/// Several types carry no context at all and send `null` here, `poke` among
/// them: the poker's handle arrives as `actor_username`, so there is nothing
/// type-specific to model for it.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationMetadata {
    /// Entry slug — with `author_username`, builds the `/{username}/{slug}` link.
    #[serde(default)]
    pub post_slug: Option<String>,

    /// Entry author handle, for deep links and `thread_reply` summaries.
    #[serde(default)]
    pub author_username: Option<String>,

    /// Reply id to highlight in the linked post detail view.
    #[serde(default)]
    pub reply_id: Option<String>,

    /// Guild display name, for `guild_new_thread` summaries.
    #[serde(default)]
    pub guild_name: Option<String>,

    /// Guild slug, for guild deep links.
    #[serde(default)]
    pub guild_slug: Option<String>,

    /// Guild thread id.
    #[serde(default)]
    pub thread_id: Option<String>,

    /// Set on guild-thread notifications.
    #[serde(default)]
    pub is_guild_thread: Option<bool>,

    /// cIRC room slug, on a `chat_mention`, for jumping to the room. One of
    /// the chat keys § Notification object lists (`roomSlug`, `roomName`,
    /// `messageContent`); `targetType` has no value for a room, so this is the
    /// only deep-link target a chat mention has. Optional like every
    /// `metadata` key.
    #[serde(default)]
    pub room_slug: Option<String>,

    /// cIRC room display name, alongside [`Self::room_slug`].
    #[serde(default)]
    pub room_name: Option<String>,

    /// The chat message that triggered the notification (v0.8.10 § Notification
    /// object lists `messageContent` among the chat keys), for a one-line
    /// preview next to the summary.
    #[serde(default)]
    pub message_content: Option<String>,

    /// The entry text a `post_mention` came from (§ Notification object:
    /// "`postContent` / `replyContent` (the mention source text)").
    #[serde(default)]
    pub post_content: Option<String>,

    /// The reply text a `reply_mention` came from.
    #[serde(default)]
    pub reply_content: Option<String>,

    /// The event's title, on the `event_*` types (v0.9.8 § Event
    /// notifications).
    #[serde(default)]
    pub event_title: Option<String>,

    /// The event's start, epoch milliseconds, on the `event_*` types. On
    /// `event_rescheduled` it is the new start. Read through
    /// [`NotificationMetadata::event_start`].
    #[serde(default, deserialize_with = "lenient_epoch_ms")]
    pub event_start_at: Option<i64>,
}

impl NotificationMetadata {
    /// [`Self::event_start_at`] as an instant, or `None` when it is missing or
    /// out of range.
    #[must_use]
    pub fn event_start(&self) -> Option<OffsetDateTime> {
        let ms = self.event_start_at?;
        OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000).ok()
    }
}

/// Read `eventStartAt` as epoch milliseconds. The spec says milliseconds, but a
/// float or an ISO string is read rather than failing: metadata is a
/// decoration on the notification, and a type error here would otherwise sink
/// the whole notifications page.
pub(crate) fn lenient_epoch_ms<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(match raw {
        Some(serde_json::Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64)),
        Some(serde_json::Value::String(s)) => {
            OffsetDateTime::parse(&s, &time::format_description::well_known::Rfc3339)
                .ok()
                .map(|t| (t.unix_timestamp_nanos() / 1_000_000) as i64)
        }
        _ => None,
    })
}

/// A notification record. Shape per API v0.8.10 § Notification object: the actor is
/// denormalized onto `actorId` / `actorUsername`, and type-dependent context
/// (deep-link slug, reply id, guild/thread info) lives under `metadata`.
///
/// Both actor fields are optional, because several types are about the reader's
/// own account and have no sender at all. Use [`Notification::actor_profile`]
/// before navigating anywhere on the strength of an actor.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Notification {
    /// The spec field is `id` (§ Notification object); `notificationId` is
    /// read too.
    #[serde(
        rename = "id",
        alias = "notificationId",
        deserialize_with = "crate::types::null_as_default"
    )]
    pub notification_id: String,

    #[serde(rename = "type")]
    pub kind: NotificationType,

    #[serde(default, deserialize_with = "crate::types::null_as_default")]
    pub read: bool,

    #[serde(default, deserialize_with = "crate::types::lenient_time")]
    pub created_at: Option<OffsetDateTime>,

    /// Actor id (denormalized so no extra lookup is needed). Optional:
    /// `system_ban` omits it, and the other account notifications carry the
    /// [`SYSTEM_ACTOR`] sentinel instead of a real uid.
    #[serde(default)]
    pub actor_id: Option<String>,

    /// Actor display handle. `None` when the notification omits the actor, and
    /// the literal [`SYSTEM_ACTOR`] on the account notifications that name a
    /// sender without there being a user behind it.
    #[serde(default)]
    pub actor_username: Option<String>,

    /// Target resource id — typically a post id for navigable notifications.
    #[serde(default)]
    pub target_id: Option<String>,

    /// Target kind — `"post"` or `"reply"`; empty for non-navigable types.
    #[serde(default)]
    pub target_type: Option<String>,

    /// Present only on some system notifications (e.g. `system_ban`).
    #[serde(default)]
    pub reason: Option<String>,

    /// Type-dependent context; unknown keys are ignored. `#[serde(default)]`
    /// covers an absent key, and `deserialize_metadata` maps an explicit
    /// `"metadata": null` (which the server sends for context-free types) to the
    /// default rather than failing to decode the whole page.
    #[serde(default, deserialize_with = "deserialize_metadata")]
    pub metadata: NotificationMetadata,
}

/// Decode a notification's `metadata`, tolerating an explicit JSON `null`.
/// Plain `#[serde(default)]` only fills in a *missing* key; a present-but-null
/// value would otherwise error with "invalid type: null, expected struct
/// NotificationMetadata" and sink the entire notifications page.
fn deserialize_metadata<'de, D>(
    deserializer: D,
) -> std::result::Result<NotificationMetadata, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<NotificationMetadata>::deserialize(deserializer)?.unwrap_or_default())
}

impl Notification {
    /// Actor display handle, or [`SYSTEM_ACTOR`] for actor-less notifications.
    ///
    /// A label to print, never a handle to act on: the fallback it returns and
    /// the `"system"` v0.8.6 puts on the wire (§ Notification object) are the
    /// same string, so this cannot tell an absent actor from a named one. Use
    /// [`Notification::actor_profile`] to decide whether there is a profile to
    /// open.
    pub fn actor_name(&self) -> &str {
        self.actor_username.as_deref().unwrap_or(SYSTEM_ACTOR)
    }

    /// The handle a client may open a profile for, or `None` when there is no
    /// profile behind this notification.
    ///
    /// v0.8.6 made both actor fields optional and gave the account
    /// notifications (`post_cooldown`, `rate_limit_warning`,
    /// `system_ban_lifted`) the literal [`SYSTEM_ACTOR`] handle, with the
    /// instruction not to open a profile for it (§ Notification object).
    /// `system_ban` omits the actor entirely. Both cases answer `None` here, so
    /// one check covers the whole family and a caller cannot mistake the
    /// sentinel for a user by reading [`Notification::actor_name`].
    ///
    /// The role and permission changes are *not* in that family, whatever the
    /// pre-v0.8.10 reading of the spec said: § How notifications are generated
    /// now states outright that `moderator_*`, `api_access_*`, `edit_access_*`,
    /// `supporter_*`, `hacker_*`, `image_permission_*` and
    /// `attachment_permission_*` "do carry `actorId` / `actorUsername` — the
    /// staff member who made the change". Testing the handle rather than the
    /// type is what makes that correction cost nothing here: those arrive with
    /// a real actor and open a real profile.
    ///
    /// The sentinel is recognised by its value rather than by
    /// [`Notification::kind`] deliberately: the type list is open-ended, so a
    /// system type this build has never heard of decodes as
    /// [`NotificationType::Unknown`] and would otherwise sail straight past a
    /// match on known kinds into a profile fetch for a user who does not exist.
    #[must_use]
    pub fn actor_profile(&self) -> Option<&str> {
        match self.actor_username.as_deref() {
            None | Some(SYSTEM_ACTOR) => None,
            Some(name) => Some(name),
        }
    }

    /// Whether this notification arrived with nobody to open — the reader's own
    /// account speaking, rather than another user. The inverse of
    /// [`Notification::actor_profile`] being `Some`, spelled out for the call
    /// sites that only want the question answered.
    ///
    /// Not the same question as "is this about my own account": since v0.8.10 a
    /// role change is about the reader's account *and* names the staff member
    /// who made it, so it answers `false` here.
    #[must_use]
    pub fn is_from_system(&self) -> bool {
        self.actor_profile().is_none()
    }

    /// Reply id to highlight when opening the linked post detail.
    pub fn reply_id(&self) -> Option<&str> {
        self.metadata.reply_id.as_deref()
    }

    /// Original thread author, for `thread_reply` summaries.
    pub fn thread_author(&self) -> Option<&str> {
        self.metadata.author_username.as_deref()
    }

    /// The cIRC room this notification points at, when the server named one.
    ///
    /// Answers for the two chat types — `chat_mention` and, since v0.8.10,
    /// `guild_chat_message`, which § Notification object gives the same
    /// `roomSlug` / `roomName` / `messageContent` keys. `None` for every other
    /// type, and for a chat notification whose metadata omits the slug, so a
    /// caller can treat the deep link as best-effort.
    #[must_use]
    pub fn chat_room_slug(&self) -> Option<&str> {
        if !matches!(
            self.kind,
            NotificationType::ChatMention | NotificationType::GuildChatMessage
        ) {
            return None;
        }
        self.metadata
            .room_slug
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// The chat message behind a chat notification, for a one-line preview
    /// (v0.8.10 § Notification object, `messageContent`).
    ///
    /// Trimmed, and `None` when empty or absent. Unlike
    /// [`Notification::chat_room_slug`] this is not gated on the type: the key
    /// is only ever sent for chat, and gating it would hide the preview on a
    /// future chat type this build decodes as
    /// [`NotificationType::Unknown`].
    #[must_use]
    pub fn message_preview(&self) -> Option<&str> {
        self.metadata
            .message_content
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// The text a mention came from (§ Notification object:
    /// "`postContent` / `replyContent` (the mention source text)"): the reply's
    /// for a `reply_mention`, the entry's for a `post_mention`, and whichever
    /// is present for anything else. Trimmed; `None` when empty or absent.
    #[must_use]
    pub fn mention_preview(&self) -> Option<&str> {
        let m = &self.metadata;
        let ordered = if self.kind == NotificationType::ReplyMention {
            [m.reply_content.as_deref(), m.post_content.as_deref()]
        } else {
            [m.post_content.as_deref(), m.reply_content.as_deref()]
        };
        ordered
            .into_iter()
            .flatten()
            .map(str::trim)
            .find(|s| !s.is_empty())
    }

    /// Guild display name, for `guild_new_thread` summaries.
    pub fn guild_display_name(&self) -> Option<&str> {
        self.metadata.guild_name.as_deref()
    }
}

/// Result of [`Client::unread_notification_count`] (API v0.9.0 § Unread Count).
///
/// The count covers the same filtered set `GET /v1/notifications` returns, so a
/// badge built on it matches the list the user then opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnreadCount {
    /// Unread notifications. The server stops counting at 100.
    #[serde(default, deserialize_with = "crate::types::null_as_default")]
    pub count: u32,

    /// Whether `count` is the true total rather than a lower bound. v0.9.0
    /// narrowed the badge rule: "99+" only when this is false *and* `count`
    /// is 100; any other count is shown as the number, whatever this says.
    /// Notifications the user has switched off never make it false. See
    /// [`UnreadCount::badge`].
    ///
    /// Defaults to `true` when the field is absent: a server that predates
    /// v0.8.6 answers with a plain exact count, and defaulting a bare `bool` to
    /// `false` would show every one of those users "99+" over an inbox of
    /// three.
    #[serde(default = "exact_by_default", deserialize_with = "exact_unless_false")]
    pub exact: bool,
}

/// Where the server stops counting unread notifications (§ Unread Count:
/// "`count` stops at 100").
const UNREAD_COUNT_CAP: u32 = 100;

/// See [`UnreadCount::exact`]: an omitted flag means an exact count.
fn exact_by_default() -> bool {
    true
}

/// A `null` reads as absent, which means exact.
fn exact_unless_false<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<bool, D::Error> {
    Ok(Option::<bool>::deserialize(d)?.unwrap_or_else(exact_by_default))
}

impl UnreadCount {
    /// The badge text § Unread Count prescribes: `"99+"` when the count is a
    /// lower bound sitting at the 100 cap, otherwise the number. One
    /// implementation so every screen showing the badge shows the same thing.
    ///
    /// Both conditions are needed (v0.9.0). An inexact count below 100 is
    /// still shown as the number rather than inflated to "99+" over an inbox
    /// that may hold only a handful.
    #[must_use]
    pub fn badge(&self) -> String {
        if !self.exact && self.count >= UNREAD_COUNT_CAP {
            "99+".to_string()
        } else {
            self.count.to_string()
        }
    }

    /// Whether there is anything unread at all. Safe on a capped count, since
    /// the cap only ever hides notifications above 100, never below 1.
    #[must_use]
    pub fn any(&self) -> bool {
        self.count > 0
    }
}

impl Default for UnreadCount {
    /// Zero unread, exactly, which is what a client shows before its first
    /// poll rather than a spurious "99+".
    fn default() -> Self {
        Self {
            count: 0,
            exact: true,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MarkAllResponse {
    #[serde(default, deserialize_with = "crate::types::null_as_default")]
    updated: u32,
    /// True while unread notifications remain beyond the 5,000 this pass
    /// marked (API v0.8.10 § Mark All as Read).
    #[serde(default, deserialize_with = "crate::types::null_as_default")]
    has_more: bool,
}

/// The `type=` values to send for a requested set of notification types.
///
/// Drops [`NotificationType::Unknown`] (a local placeholder, never a value the
/// server accepts), removes repeats (§ List Notifications ignores them anyway,
/// but they spend room against the cap), and truncates to
/// [`MAX_NOTIFICATION_TYPE_FILTERS`]. Order follows the caller's, so a truncated
/// filter keeps whichever types were asked for first.
fn filter_type_values(types: &[NotificationType]) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::with_capacity(types.len());
    for t in types {
        if *t == NotificationType::Unknown {
            continue;
        }
        let wire = t.wire();
        if !out.contains(&wire) {
            out.push(wire);
        }
        if out.len() == MAX_NOTIFICATION_TYPE_FILTERS {
            break;
        }
    }
    out
}

/// Filter for listing notifications.
#[derive(Debug, Clone, Copy, Default)]
pub enum NotificationsFilter {
    #[default]
    All,
    Unread,
    Read,
}

impl Client {
    /// `GET /v1/notifications` with optional `read=` and `type=` filters.
    /// Pass an empty `types` slice to omit the type filter.
    ///
    /// Since v0.8.6 the server drops notifications the user has muted, blocked
    /// or switched off under `notifications` in `GET /v1/settings`, and it
    /// filters *after* taking the page (§ List Notifications). A page can
    /// therefore come back shorter than `limit`, or even empty, while more
    /// notifications wait behind it. Keep paging while the returned cursor is
    /// `Some`; treating a short page as the end silently truncates the user's
    /// notifications at the first muted one.
    pub async fn list_notifications(
        &self,
        cursor: Option<&str>,
        limit: Option<u32>,
        filter: NotificationsFilter,
        types: &[NotificationType],
    ) -> Result<(Vec<Notification>, Option<String>)> {
        let limit = limit.unwrap_or(DEFAULT_PAGE_LIMIT).clamp(1, MAX_PAGE_LIMIT);
        let mut query: Vec<(&str, String)> = vec![("limit", limit.to_string())];
        if let Some(c) = cursor {
            query.push(("cursor", c.to_string()));
        }
        match filter {
            NotificationsFilter::All => {}
            NotificationsFilter::Unread => query.push(("read", "false".to_string())),
            NotificationsFilter::Read => query.push(("read", "true".to_string())),
        }
        let wanted = filter_type_values(types);
        if !wanted.is_empty() {
            query.push(("type", wanted.join(",")));
        }
        self.request_page(
            EndpointKey::NotificationsList,
            Method::GET,
            "/v1/notifications",
            &query,
        )
        .await
    }

    /// `GET /v1/notifications/unread-count`. Cached server-side ~5 s, and
    /// marking anything read clears that cache, so the count drops on the next
    /// poll rather than lagging five seconds behind the user's own action
    /// (API v0.8.10 § Unread Count).
    ///
    /// Returns the count *and* [`UnreadCount::exact`], because the number alone
    /// is not enough to render the badge: above 100 unread the server counts
    /// only the 100 most recent and the spec asks for "99+" instead of the
    /// figure. [`UnreadCount::badge`] applies that rule.
    pub async fn unread_notification_count(&self) -> Result<UnreadCount> {
        self.request::<UnreadCount, ()>(
            EndpointKey::NotificationsUnreadCount,
            Method::GET,
            "/v1/notifications/unread-count",
            &[],
            None,
        )
        .await
    }

    /// `PATCH /v1/notifications/:id` — mark a single notification as read.
    pub async fn mark_notification_read(&self, notification_id: &str) -> Result<()> {
        let path = format!("/v1/notifications/{}", crate::client::seg(notification_id)?);
        self.request_unit(
            EndpointKey::NotificationsMarkRead,
            Method::PATCH,
            &path,
            &[],
        )
        .await
    }

    /// `POST /v1/notifications/read-all`, mark every unread notification as
    /// read. Returns how many were marked, added up across every call made.
    ///
    /// One request marks at most 5,000 and answers `hasMore` when unread
    /// notifications remain (API v0.8.10 § Mark All as Read), so this calls the
    /// endpoint again until the server says it is done. Doing that here rather
    /// than in each caller is what makes the name true: a single call leaves an
    /// inbox over 5,000 partly unread, and "mark all as read" that quietly
    /// doesn't is worse than an error. Each pass goes through the ordinary
    /// request path, so it draws its own rate-limiter grant and honours any
    /// `429` penalty exactly like a caller-driven loop would.
    ///
    /// The loop stops early, keeping the total it has, in two cases a runaway
    /// `hasMore` could otherwise turn into an endless one: after the
    /// `MAX_READ_ALL_PASSES` cap of 50 passes, a quarter of a million
    /// notifications, and when a pass reports `hasMore` having marked nothing,
    /// which is no progress by definition. Both are logged at warn level.
    /// Anything left over is picked up by the next call.
    ///
    /// A pass that fails returns its error rather than the partial total. The
    /// passes that had already succeeded still stand on the server, so the
    /// remedy is the same in every case: call again, or just refresh the unread
    /// count, which is what a caller does after this anyway.
    pub async fn mark_all_notifications_read(&self) -> Result<u32> {
        let mut total: u32 = 0;
        for pass in 1..=MAX_READ_ALL_PASSES {
            let r: MarkAllResponse = self
                .request::<MarkAllResponse, ()>(
                    EndpointKey::NotificationsMarkAllRead,
                    Method::POST,
                    "/v1/notifications/read-all",
                    &[],
                    None,
                )
                .await?;
            total = total.saturating_add(r.updated);
            if !r.has_more {
                return Ok(total);
            }
            if r.updated == 0 {
                tracing::warn!(
                    total,
                    pass,
                    "read-all reported more to do having marked nothing, stopping"
                );
                return Ok(total);
            }
        }
        tracing::warn!(
            total,
            passes = MAX_READ_ALL_PASSES,
            "read-all still reported more to do, stopping"
        );
        Ok(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mention_carries_the_text_it_came_from() {
        let n: Notification = serde_json::from_str(
            r#"{"id":"n1","type":"reply_mention","actorUsername":"trinity",
                "metadata":{"postContent":"the entry","replyContent":"  hey @neo  "}}"#,
        )
        .unwrap();
        assert_eq!(n.mention_preview(), Some("hey @neo"));
        let n: Notification = serde_json::from_str(
            r#"{"id":"n2","type":"post_mention","metadata":{"postContent":"look @neo"}}"#,
        )
        .unwrap();
        assert_eq!(n.mention_preview(), Some("look @neo"));
        let n: Notification =
            serde_json::from_str(r#"{"id":"n3","type":"post_mention","metadata":null}"#).unwrap();
        assert_eq!(n.mention_preview(), None);
    }

    #[test]
    fn a_chat_mention_carries_its_room_in_metadata() {
        // § Notification object lists the chat keys; targetType has no value
        // for a room, so this key is the only way to know which room it means.
        let n: Notification = serde_json::from_str(
            r#"{"id":"n1","type":"chat_mention","actorUsername":"trinity",
                "metadata":{"roomSlug":"general","roomName":"General"}}"#,
        )
        .unwrap();
        assert_eq!(n.chat_room_slug(), Some("general"));
        assert_eq!(n.metadata.room_name.as_deref(), Some("General"));
    }

    #[test]
    fn a_chat_mention_without_a_room_degrades_instead_of_guessing() {
        let n: Notification =
            serde_json::from_str(r#"{"id":"n1","type":"chat_mention","actorUsername":"trinity"}"#)
                .unwrap();
        assert_eq!(n.chat_room_slug(), None);
    }

    #[test]
    fn only_a_chat_type_reports_a_room() {
        // A stray roomSlug on a non-chat type is not a deep link, and following
        // it would take the reader somewhere they did not ask to go.
        let n: Notification =
            serde_json::from_str(r#"{"id":"n1","type":"reply","metadata":{"roomSlug":"general"}}"#)
                .unwrap();
        assert_eq!(n.chat_room_slug(), None);
    }

    #[test]
    fn a_guild_chat_message_deep_links_like_a_chat_mention() {
        // v0.8.10 § Notification object gives the chat types the same metadata
        // keys, so the guild room has to be as navigable as the cIRC one.
        let n: Notification = serde_json::from_str(
            r#"{"id":"n1","type":"guild_chat_message","actorUsername":"trinity",
                "metadata":{"roomSlug":"night-owls","roomName":"Night Owls",
                            "messageContent":"  anyone up?  "}}"#,
        )
        .unwrap();
        assert_eq!(n.kind, NotificationType::GuildChatMessage);
        assert_eq!(n.chat_room_slug(), Some("night-owls"));
        assert_eq!(n.metadata.room_name.as_deref(), Some("Night Owls"));
        assert_eq!(n.message_preview(), Some("anyone up?"), "trimmed");
        assert_eq!(n.actor_profile(), Some("trinity"));
    }

    #[test]
    fn a_blank_message_preview_reads_as_absent() {
        for raw in [
            r#"{"id":"n1","type":"chat_mention"}"#,
            r#"{"id":"n1","type":"chat_mention","metadata":{"messageContent":null}}"#,
            r#"{"id":"n1","type":"chat_mention","metadata":{"messageContent":"   "}}"#,
        ] {
            let n: Notification = serde_json::from_str(raw).unwrap();
            assert_eq!(n.message_preview(), None, "{raw}");
        }
    }

    #[test]
    fn notification_type_deserializes_snake_case() {
        let kinds = [
            ("bookmark", NotificationType::Bookmark),
            ("reply", NotificationType::Reply),
            ("thread_reply", NotificationType::ThreadReply),
            ("new_follower", NotificationType::NewFollower),
            ("dm_message", NotificationType::DmMessage),
            ("guild_new_thread", NotificationType::GuildNewThread),
            (
                "attachment_permission_granted",
                NotificationType::AttachmentPermissionGranted,
            ),
        ];
        for (s, expected) in kinds {
            let t: NotificationType =
                serde_json::from_str(&format!("\"{s}\"")).expect("must decode");
            assert_eq!(t, expected, "decoding {s}");
        }
    }

    #[test]
    fn the_v0810_notification_types_decode_as_themselves() {
        // Six more in § List Notifications. Until they were modelled each one
        // decoded as `Unknown` and was summarised as a bare "notice about your
        // account", which is wrong for a gift and wrong for a guild chat
        // message.
        let kinds = [
            ("guild_chat_message", NotificationType::GuildChatMessage),
            (
                "moderator_permissions_changed",
                NotificationType::ModeratorPermissionsChanged,
            ),
            ("edit_access_granted", NotificationType::EditAccessGranted),
            ("edit_access_removed", NotificationType::EditAccessRemoved),
            ("gift_received", NotificationType::GiftReceived),
            ("gift_sent", NotificationType::GiftSent),
        ];
        for (s, expected) in kinds {
            let t: NotificationType =
                serde_json::from_str(&format!("\"{s}\"")).expect("must decode");
            assert_eq!(t, expected, "decoding {s}");
            assert_eq!(t.wire(), s, "wire form of {s}");
        }
    }

    #[test]
    fn the_v098_event_notifications_decode_with_their_metadata() {
        let kinds = [
            ("event_starting", NotificationType::EventStarting),
            ("event_attending", NotificationType::EventAttending),
            ("event_rescheduled", NotificationType::EventRescheduled),
            ("event_cancelled", NotificationType::EventCancelled),
        ];
        for (s, expected) in kinds {
            let t: NotificationType =
                serde_json::from_str(&format!("\"{s}\"")).expect("must decode");
            assert_eq!(t, expected, "decoding {s}");
            assert_eq!(t.wire(), s, "wire form of {s}");
        }

        let n: Notification = serde_json::from_str(
            r#"{"id":"n1","type":"event_rescheduled","actorId":"u1","actorUsername":"alice",
                "targetId":"p1","targetType":"post",
                "metadata":{"eventTitle":"Listening party","eventStartAt":1798138800000,
                            "postSlug":"listening-party","authorUsername":"alice"}}"#,
        )
        .unwrap();
        assert_eq!(n.kind, NotificationType::EventRescheduled);
        assert_eq!(n.metadata.event_title.as_deref(), Some("Listening party"));
        assert_eq!(n.metadata.post_slug.as_deref(), Some("listening-party"));
        assert_eq!(
            n.metadata.event_start(),
            Some(time::macros::datetime!(2026-12-24 19:00 UTC))
        );
    }

    #[test]
    fn an_odd_event_start_costs_the_start_not_the_page() {
        for (raw, want) in [
            (
                r#"{"eventStartAt":"2026-12-24T19:00:00Z"}"#,
                Some(1_798_138_800_000),
            ),
            (
                r#"{"eventStartAt":1798138800000.0}"#,
                Some(1_798_138_800_000),
            ),
            (r#"{"eventStartAt":null}"#, None),
            (r#"{"eventStartAt":{"seconds":1}}"#, None),
            (r#"{"eventStartAt":"soon"}"#, None),
        ] {
            let m: NotificationMetadata = serde_json::from_str(raw).expect(raw);
            assert_eq!(m.event_start_at, want, "{raw}");
        }
    }

    #[test]
    fn a_role_change_names_the_staff_member_who_made_it() {
        // v0.8.10 § How notifications are generated: the role and permission
        // changes "do carry actorId / actorUsername". Treating them as
        // senderless would strand the reader with no way to see who did it.
        let n: Notification = serde_json::from_str(
            r#"{"id":"n1","type":"moderator_permissions_changed",
                "actorId":"u9","actorUsername":"morpheus","reason":"scope widened"}"#,
        )
        .unwrap();
        assert_eq!(n.actor_profile(), Some("morpheus"));
        assert!(!n.is_from_system());
        assert_eq!(n.reason.as_deref(), Some("scope widened"));
    }

    #[test]
    fn the_type_filter_is_deduplicated_capped_and_free_of_unknown() {
        use NotificationType::{Bookmark, GiftSent, Reply, Unknown};

        // Repeats spend room against the cap for nothing (§ List Notifications
        // ignores them), and `Unknown` is this client's own placeholder — its
        // "unknown" wire form would turn the whole filter into a 400.
        let picked = filter_type_values(&[Reply, Bookmark, Reply, Unknown, GiftSent]);
        assert_eq!(
            picked,
            vec!["reply", "bookmark", "gift_sent"],
            "caller order is kept"
        );

        assert!(filter_type_values(&[]).is_empty());
        assert!(
            filter_type_values(&[Unknown]).is_empty(),
            "a filter of nothing but Unknown must omit `type=` rather than send an empty one"
        );

        // Thirty-one distinct types truncate to the documented ceiling.
        let many: Vec<NotificationType> = ALL_KNOWN_TYPES.to_vec();
        assert!(
            many.len() > MAX_NOTIFICATION_TYPE_FILTERS,
            "the type list has outgrown the filter, which is exactly why the cap exists"
        );
        let picked = filter_type_values(&many);
        assert_eq!(picked.len(), MAX_NOTIFICATION_TYPE_FILTERS);
        assert_eq!(
            picked[0],
            many[0].wire(),
            "truncation keeps the types asked for first"
        );
    }

    /// Every type this build models, `Unknown` aside. Used to prove the filter
    /// cap actually bites.
    const ALL_KNOWN_TYPES: &[NotificationType] = {
        use NotificationType::*;
        &[
            Bookmark,
            Reply,
            ThreadReply,
            NewFollower,
            Unfollowed,
            NewPostFollowing,
            NewPostFriend,
            Poke,
            ChatMention,
            PostMention,
            ReplyMention,
            GraffitiMention,
            DmMessage,
            GuildNewThread,
            GuildChatMessage,
            SupporterGranted,
            SupporterRemoved,
            HackerGranted,
            HackerRemoved,
            ModeratorGranted,
            ModeratorRemoved,
            ModeratorPermissionsChanged,
            ApiAccessGranted,
            ApiAccessRemoved,
            EditAccessGranted,
            EditAccessRemoved,
            ImagePermissionGranted,
            ImagePermissionRemoved,
            AttachmentPermissionGranted,
            AttachmentPermissionRemoved,
            SystemBan,
            SystemBanLifted,
            PostCooldown,
            RateLimitWarning,
            GiftReceived,
            GiftSent,
            EventStarting,
            EventAttending,
            EventRescheduled,
            EventCancelled,
        ]
    };

    #[test]
    fn the_v086_notification_types_decode_as_themselves() {
        // All eight are new in § List Notifications. Before they were modelled
        // every one of them decoded as `Unknown`, which is also what a genuinely
        // unrecognised future type decodes as, so a client could not tell "we
        // don't render this yet" from "this build is out of date".
        let kinds = [
            ("graffiti_mention", NotificationType::GraffitiMention),
            ("moderator_granted", NotificationType::ModeratorGranted),
            ("moderator_removed", NotificationType::ModeratorRemoved),
            ("api_access_granted", NotificationType::ApiAccessGranted),
            ("api_access_removed", NotificationType::ApiAccessRemoved),
            ("system_ban_lifted", NotificationType::SystemBanLifted),
            ("post_cooldown", NotificationType::PostCooldown),
            ("rate_limit_warning", NotificationType::RateLimitWarning),
        ];
        for (s, expected) in kinds {
            let t: NotificationType =
                serde_json::from_str(&format!("\"{s}\"")).expect("must decode");
            assert_eq!(t, expected, "decoding {s}");
            assert_eq!(t.wire(), s, "wire form of {s}");
        }
    }

    #[test]
    fn unknown_notification_type_falls_through() {
        let t: NotificationType = serde_json::from_str("\"some_new_type_2027\"").expect("decode");
        assert_eq!(t, NotificationType::Unknown);
    }

    #[test]
    fn notification_type_wire_round_trips() {
        for variant in [
            NotificationType::Bookmark,
            NotificationType::Reply,
            NotificationType::ThreadReply,
            NotificationType::Poke,
            NotificationType::SystemBan,
        ] {
            let s = format!("\"{}\"", variant.wire());
            let decoded: NotificationType = serde_json::from_str(&s).unwrap();
            assert_eq!(decoded, variant);
        }
    }

    #[test]
    fn notification_decodes_minimal_shape() {
        let raw = r#"{
            "id": "n1",
            "type": "reply",
            "read": false,
            "createdAt": "2026-03-27T10:12:01Z",
            "actorId": "u1",
            "actorUsername": "alice",
            "targetId": "p1",
            "targetType": "post",
            "metadata": {"postSlug": "my-entry", "authorUsername": "me", "replyId": "r1"}
        }"#;
        let n: Notification = serde_json::from_str(raw).unwrap();
        assert_eq!(n.notification_id, "n1");
        assert_eq!(n.kind, NotificationType::Reply);
        assert!(!n.read);
        assert!(n.created_at.is_some());
        assert_eq!(n.actor_name(), "alice");
        assert_eq!(n.target_id.as_deref(), Some("p1"));
        assert_eq!(n.target_type.as_deref(), Some("post"));
        assert_eq!(n.reply_id(), Some("r1"));
        assert_eq!(n.metadata.post_slug.as_deref(), Some("my-entry"));
        assert_eq!(n.thread_author(), Some("me"));
    }

    #[test]
    fn notification_accepts_id_alias() {
        let raw = r#"{"id":"n1","type":"poke"}"#;
        let n: Notification = serde_json::from_str(raw).unwrap();
        assert_eq!(n.notification_id, "n1");
        assert_eq!(n.kind, NotificationType::Poke);
    }

    #[test]
    fn notification_tolerates_null_metadata() {
        // The server sends `"metadata": null` for context-free types (e.g.
        // chat mentions). `#[serde(default)]` alone can't absorb an explicit
        // null, so this must not fail the whole decode.
        let raw = r#"{"id":"n1","type":"chat_mention","metadata":null}"#;
        let n: Notification = serde_json::from_str(raw).unwrap();
        assert_eq!(n.notification_id, "n1");
        assert_eq!(n.kind, NotificationType::ChatMention);
        assert!(n.metadata.post_slug.is_none());
        assert!(n.reply_id().is_none());
    }

    #[test]
    fn notification_page_survives_one_null_metadata() {
        // A single null-metadata entry mixed with a fully-populated one must
        // still decode the page (the live-repro shape from cs-tui.log).
        let raw = r#"[
            {"id":"a","type":"chat_mention","metadata":{"roomName":"The Sprawl"}},
            {"id":"b","type":"poke","metadata":null}
        ]"#;
        let ns: Vec<Notification> = serde_json::from_str(raw).unwrap();
        assert_eq!(ns.len(), 2);
        assert_eq!(ns[1].notification_id, "b");
    }

    #[test]
    fn poke_notification_carries_only_its_actor() {
        // v0.8.4 § How notifications are generated added `poke` to the list a
        // client can trigger (`POST /v1/users/:username/poke`). It has no
        // type-dependent context: the poker is the actor, there is no target
        // and no metadata, so nothing extra has to be modelled for it.
        let raw = r#"{
            "id": "n9",
            "type": "poke",
            "actorId": "u2",
            "actorUsername": "bob",
            "read": false,
            "createdAt": "2026-08-01T09:00:00Z",
            "metadata": null
        }"#;
        let n: Notification = serde_json::from_str(raw).unwrap();
        assert_eq!(n.kind, NotificationType::Poke);
        assert_eq!(n.actor_name(), "bob");
        assert_eq!(n.actor_id.as_deref(), Some("u2"));
        assert!(n.target_id.is_none());
        assert!(n.target_type.is_none());
        assert!(n.reply_id().is_none());
        assert!(n.created_at.is_some());
    }

    #[test]
    fn notification_tolerates_missing_fields() {
        let raw = r#"{"id":"n1","type":"poke"}"#;
        let n: Notification = serde_json::from_str(raw).unwrap();
        assert!(!n.read);
        assert!(n.created_at.is_none());
        assert_eq!(n.actor_name(), "system");
        assert!(n.target_id.is_none());
        assert!(n.reply_id().is_none());
    }

    #[test]
    fn an_account_notification_offers_no_profile_to_open() {
        // § Notification object: `post_cooldown`, `rate_limit_warning` and
        // `system_ban_lifted` carry the literal "system", which is also what
        // `actor_name` invents for an absent actor, so the display string
        // cannot be used to decide whether there is a profile behind it.
        let raw = r#"{
            "id": "n1",
            "type": "post_cooldown",
            "actorUsername": "system",
            "reason": "posting too quickly, saved as a note",
            "metadata": null
        }"#;
        let n: Notification = serde_json::from_str(raw).unwrap();
        assert_eq!(n.kind, NotificationType::PostCooldown);
        assert_eq!(n.actor_name(), "system", "still fine as a label");
        assert_eq!(n.actor_profile(), None, "but there is nobody to open");
        assert!(n.is_from_system());
        assert_eq!(
            n.reason.as_deref(),
            Some("posting too quickly, saved as a note")
        );
    }

    #[test]
    fn a_ban_omits_the_actor_entirely_and_reads_the_same_way() {
        // `system_ban` sends no actor at all, the other half of the same case.
        let n: Notification =
            serde_json::from_str(r#"{"id":"n2","type":"system_ban","reason":"spam"}"#).unwrap();
        assert_eq!(n.actor_name(), SYSTEM_ACTOR);
        assert_eq!(n.actor_profile(), None);
        assert!(n.is_from_system());
    }

    #[test]
    fn a_real_actor_still_has_a_profile_to_open() {
        let n: Notification =
            serde_json::from_str(r#"{"id":"n3","type":"new_follower","actorUsername":"alice"}"#)
                .unwrap();
        assert_eq!(n.actor_profile(), Some("alice"));
        assert!(!n.is_from_system());
    }

    #[test]
    fn an_unmodelled_system_type_is_still_recognised_as_actorless() {
        // The sentinel is read off the actor, not off the type, so a system
        // notification invented after this build decodes as `Unknown` and is
        // still not offered as a profile link.
        let raw = r#"{"id":"n4","type":"system_something_2027","actorUsername":"system"}"#;
        let n: Notification = serde_json::from_str(raw).unwrap();
        assert_eq!(n.kind, NotificationType::Unknown);
        assert!(n.is_from_system());
    }

    #[test]
    fn unread_count_decodes_both_documented_shapes() {
        let exact: UnreadCount = serde_json::from_str(r#"{"count":7,"exact":true}"#).unwrap();
        assert_eq!(exact.count, 7);
        assert!(exact.exact);
        assert_eq!(exact.badge(), "7");
        assert!(exact.any());

        // Over 100 unread the server stops counting, and § Unread Count asks
        // for "99+" rather than the capped figure.
        let capped: UnreadCount = serde_json::from_str(r#"{"count":100,"exact":false}"#).unwrap();
        assert_eq!(capped.count, 100);
        assert!(!capped.exact);
        assert_eq!(capped.badge(), "99+");

        // Muted notifications never affect `exact` (v0.9.0 § Unread Count).
        let muted_pile: UnreadCount = serde_json::from_str(r#"{"count":2,"exact":true}"#).unwrap();
        assert_eq!(muted_pile.badge(), "2");
    }

    #[test]
    fn an_inexact_count_below_the_cap_shows_the_number() {
        // v0.9.0: "99+" only when `exact` is false *and* `count` is 100.
        let r = UnreadCount {
            count: 12,
            exact: false,
        };
        assert_eq!(r.badge(), "12");
    }

    #[test]
    fn a_count_with_no_exact_flag_is_treated_as_exact() {
        // Defaulting the bool would make it false and show "99+" over an inbox
        // of three on any server that predates the flag.
        let r: UnreadCount = serde_json::from_str(r#"{"count":3}"#).unwrap();
        assert!(r.exact);
        assert_eq!(r.badge(), "3");

        let empty: UnreadCount = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, UnreadCount::default());
        assert_eq!(empty.badge(), "0");
        assert!(!empty.any());
    }

    #[test]
    fn mark_all_response_decodes() {
        let r: MarkAllResponse = serde_json::from_str(r#"{"updated":12,"hasMore":false}"#).unwrap();
        assert_eq!(r.updated, 12);
        assert!(!r.has_more);

        let more: MarkAllResponse =
            serde_json::from_str(r#"{"updated":5000,"hasMore":true}"#).unwrap();
        assert_eq!(more.updated, 5000);
        assert!(more.has_more, "5,000 is one full pass, so more remain");

        // A server that predates the flag answers without it, which has to read
        // as "nothing left" or one pass would loop until the safety cap.
        let legacy: MarkAllResponse = serde_json::from_str(r#"{"updated":12}"#).unwrap();
        assert!(!legacy.has_more);
    }
}
