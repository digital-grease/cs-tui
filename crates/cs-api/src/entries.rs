//! Entry (post) read and write endpoints (`/v1/posts`, API v0.9.8).
//!
//! Covers the feed, single-entry reads, slug resolution, create, edit, delete
//! and reporting. Editing (§ Edit Entry) is limited to supporters, within 5
//! minutes of publishing, on their own entries. The server owns both rules, so
//! this module sends the request and lets the `403` surface.
//!
//! Attachments on the write path are audio only since v0.8.10 (§ Create Entry).
//! Images travel as inline markdown in `content`, pointing at a URL the website
//! already hosts, and are uploaded there; sending `"type": "image"` here is a
//! `400`. [`validate_write_attachments`] refuses one locally so it costs no
//! rate-limit token.
//!
//! v0.9.0 adds an optional `contentWarning` (max 60 characters) on create and
//! edit. Readers see `CW: <warning>` in place of the entry and reveal the title,
//! body and attachments only on request; that masking is the UI's job, this
//! module only carries and checks the field.
use reqwest::Method;
use serde::{Deserialize, Serialize, Serializer};
use time::OffsetDateTime;

use crate::client::Client;
use crate::endpoint::EndpointKey;
use crate::error::{ApiError, Result};
use crate::events::{validate_event, without_events_topic, Event};
use crate::profile_patch::Patch;
use crate::types::{
    text_len, validate_flag_reason, validate_write_attachments, Attachment, Entry, FlagBody,
    FlagResponse,
};

const MAX_CONTENT_LEN: usize = 32_768;
const MAX_TOPICS: usize = 3;
const MAX_TITLE_LEN: usize = 100;
const MAX_SLUG_LEN: usize = 60;
/// Ceiling on an entry's `contentWarning` (v0.9.0 § Create Entry).
pub const MAX_CONTENT_WARNING_LEN: usize = 60;

/// Slugs the server reserves and will reject if submitted.
const RESERVED_SLUGS: &[&str] = &[
    "blog", "jukebox", "public", "replies", "index", "edit", "new", "admin",
];

const DEFAULT_PAGE_LIMIT: u32 = 20;
const MAX_PAGE_LIMIT: u32 = 50;

impl Client {
    /// `GET /v1/posts` — the home feed. Pass `None` for the first page; thread
    /// the returned cursor for subsequent pages. `limit` is clamped to 1–50
    /// (spec ceiling) with a default of 20.
    ///
    /// Since v0.8.10 the feed also carries guild forum threads, but only from
    /// guilds the caller belongs to and only while `showGuildPostsInFeed` is on
    /// (§ List Entries, § Settings). The server filters *after* taking the page,
    /// so a page can come back shorter than `limit`, or empty, with more entries
    /// waiting behind it. Keep paging while the returned cursor is `Some`;
    /// treating a short page as the end of the feed truncates it at the first
    /// filtered thread.
    pub async fn list_entries(
        &self,
        cursor: Option<&str>,
        limit: Option<u32>,
    ) -> Result<(Vec<Entry>, Option<String>)> {
        let query = feed_query(cursor, limit, None);
        self.request_page(EndpointKey::EntriesList, Method::GET, "/v1/posts", &query)
            .await
    }

    /// `GET /v1/posts?audio=1`, the jukebox: only entries with an audio
    /// attachment (v0.9.8 § List Entries). With `genre`, only tracks in that
    /// genre (`genre` implies `audio=1`; case is ignored and spaces count as
    /// hyphens, so `"Hip Hop"` and `"hip-hop"` are the same filter). A blank
    /// genre means every genre.
    ///
    /// Same endpoint, budget and paging rules as
    /// [`list_entries`](Client::list_entries), short pages included: keep paging
    /// while the cursor is `Some`.
    pub async fn list_jukebox(
        &self,
        cursor: Option<&str>,
        limit: Option<u32>,
        genre: Option<&str>,
    ) -> Result<(Vec<Entry>, Option<String>)> {
        let query = feed_query(cursor, limit, Some(genre.and_then(normalize_genre)));
        self.request_page(EndpointKey::EntriesList, Method::GET, "/v1/posts", &query)
            .await
    }

    /// `GET /v1/posts/:id` — fetch a single entry.
    pub async fn get_entry(&self, post_id: &str) -> Result<Entry> {
        let path = format!("/v1/posts/{}", crate::client::seg(post_id)?);
        self.request::<Entry, ()>(EndpointKey::EntriesGet, Method::GET, &path, &[], None)
            .await
    }

    /// `POST /v1/posts` — create a new entry. Returns the created entry's id,
    /// final slug (server may suffix on collision), and any echo-back title.
    ///
    /// Everything but `content` is optional; see [`NewEntry`] for each field.
    /// The entry is checked against § Create Entry before it is sent, so a
    /// certain `400` does not cost a rate-limit token, and normalised the way
    /// the server would read it: a blank title, slug or warning is left off,
    /// and the server-managed `events` topic is never sent.
    ///
    /// Rate limit: 2/min, 24/day.
    pub async fn create_entry(&self, entry: &NewEntry) -> Result<CreatedEntry> {
        let body = entry.normalized(OffsetDateTime::now_utc())?;
        let r: CreateEntryResponse = self
            .request(
                EndpointKey::EntriesCreate,
                Method::POST,
                "/v1/posts",
                &[],
                Some(&body),
            )
            .await?;
        Ok(CreatedEntry {
            post_id: r.post_id,
            slug: r.slug,
            title: r.title,
        })
    }

    /// `PATCH /v1/posts/:id`, edit an entry you published (v0.8.4 § Edit
    /// Entry). Only the fields set on `edit` are sent, and only what is sent
    /// changes.
    ///
    /// Returns the echoed `postId`. The server does not return the updated
    /// entry, so re-fetch with [`get_entry`](Client::get_entry) when the UI
    /// needs the new `editedAt`. `createdAt` never changes and an edit sends no
    /// notifications.
    ///
    /// Editing is a supporter feature and only works within 5 minutes of
    /// publishing, on your own entry; outside that the server answers `403`.
    ///
    /// An empty `edit` is a `400` server-side, so it is rejected here before it
    /// costs a rate-limit token.
    ///
    /// Rate limit: 5/min, 30/day.
    pub async fn edit_entry(&self, post_id: &str, edit: &EntryEdit) -> Result<String> {
        if edit.is_empty() {
            return Err(ApiError::Config(
                "entry edit must change at least one field".into(),
            ));
        }
        if let Some(content) = &edit.content {
            validate_content(content)?;
        }
        if let Some(title) = &edit.title {
            validate_title(title.as_str())?;
        }
        if let Some(cw) = &edit.content_warning {
            validate_content_warning(cw)?;
        }
        if let Some(attachments) = &edit.attachments {
            validate_write_attachments(attachments)?;
        }
        if let Some(topics) = &edit.topics {
            // `events` belongs to the server, and counting it here would refuse
            // an edit that only round-trips the topics of an entry that has an
            // event. `normalized` below is what drops it from the wire.
            validate_topics(&without_events_topic(topics))?;
        }
        if let Patch::Set(event) = &edit.event {
            // Whether a past start is allowed depends on whether it changed,
            // which only the caller can tell; it checks that one rule.
            validate_event(&event.trimmed(), None)?;
        }
        let edit = edit.normalized();
        let path = format!("/v1/posts/{}", crate::client::seg(post_id)?);
        let r: EditEntryResponse = self
            .request(
                EndpointKey::EntriesEdit,
                Method::PATCH,
                &path,
                &[],
                Some(&edit),
            )
            .await?;
        Ok(r.post_id)
    }

    /// `DELETE /v1/posts/:id` — soft-delete an entry. Only the author can.
    pub async fn delete_entry(&self, post_id: &str) -> Result<()> {
        let path = format!("/v1/posts/{}", crate::client::seg(post_id)?);
        self.request_unit(EndpointKey::EntriesDelete, Method::DELETE, &path, &[])
            .await
    }

    /// `POST /v1/posts/:id/flag`, report an entry for review (v0.8.4 § Flag an
    /// Entry). `reason` is optional, max 500 characters.
    ///
    /// Reporting is idempotent: reporting the same entry again files nothing
    /// new and answers `200` with `alreadyFlagged`, which is a success and not
    /// an error. Branch on [`FlagResponse::is_new`] rather than on the status
    /// code, and retry freely. Reports cannot be withdrawn, and reporting your
    /// own entry is a `403`.
    ///
    /// Rate limit: 5/min, 20/hour, 50/day, one budget shared with
    /// [`flag_reply`](Client::flag_reply) and the cIRC message flag endpoint.
    pub async fn flag_entry(&self, post_id: &str, reason: Option<&str>) -> Result<FlagResponse> {
        validate_flag_reason(reason)?;
        let body = FlagBody { reason };
        let path = format!("/v1/posts/{}/flag", crate::client::seg(post_id)?);
        self.request(EndpointKey::Flag, Method::POST, &path, &[], Some(&body))
            .await
    }

    /// `GET /v1/users/:username/posts/:slug` — resolve an entry by its
    /// per-author URL slug (v0.3.7+). Returns the same shape as `get_entry`;
    /// 404 if no entry matches that `(username, slug)` pair.
    pub async fn get_entry_by_slug(&self, username: &str, slug: &str) -> Result<Entry> {
        let path = format!(
            "/v1/users/{}/posts/{}",
            crate::client::seg(username)?,
            crate::client::seg(slug)?
        );
        self.request::<Entry, ()>(
            EndpointKey::UsersGetPostBySlug,
            Method::GET,
            &path,
            &[],
            None,
        )
        .await
    }
}

/// A new entry for [`Client::create_entry`] (`POST /v1/posts`, § Create
/// Entry). Build one from [`Default`] and set what the user chose.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NewEntry {
    /// Required, markdown, max 32,768 characters.
    pub content: String,
    /// Free-form, max 100 characters. Blank means none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Lowercase `[a-z0-9-]`, max 60, unique per author. Blank lets the server
    /// generate one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    /// Max 3, lowercase. `events` is the server's and is dropped before
    /// sending.
    pub topics: Vec<String>,
    /// Visible without login.
    pub is_public: bool,
    /// The spec field is literally `isNSFW`.
    #[serde(rename = "isNSFW")]
    pub is_nsfw: bool,
    /// The short phrase readers see before the entry (v0.9.0), max 60
    /// characters. Blank means none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_warning: Option<String>,
    /// At most one, audio only. Build it with [`Attachment::audio`]. Left off
    /// the wire, rather than sent as `[]`, when there is none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
    /// Nobody can reply, the author included (v0.9.8). Fixed once published,
    /// so this is the only chance to set it. Sent only when on.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub replies_disabled: bool,
    /// The entry's event (v0.9.8 § Events). Its start has to be in the future.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event: Option<Event>,
}

impl NewEntry {
    /// The body to send: validated against § Create Entry, with blanks left
    /// off and the server-managed `events` topic removed. `now` is for the
    /// event's "must start in the future" rule.
    fn normalized(&self, now: OffsetDateTime) -> Result<Self> {
        let blank_to_none = |v: &Option<String>| {
            v.as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        };
        let body = Self {
            content: self.content.clone(),
            title: blank_to_none(&self.title),
            slug: blank_to_none(&self.slug),
            topics: without_events_topic(&self.topics),
            is_public: self.is_public,
            is_nsfw: self.is_nsfw,
            content_warning: blank_to_none(&self.content_warning),
            attachments: self.attachments.clone(),
            replies_disabled: self.replies_disabled,
            event: self.event.as_ref().map(Event::trimmed),
        };
        validate_content_topics(&body.content, &body.topics)?;
        if let Some(cw) = &body.content_warning {
            validate_content_warning(cw)?;
        }
        if let Some(t) = &body.title {
            validate_title(t)?;
        }
        if let Some(s) = &body.slug {
            validate_slug(s)?;
        }
        validate_write_attachments(&body.attachments)?;
        if let Some(event) = &body.event {
            validate_event(event, Some(now))?;
        }
        Ok(body)
    }
}

/// Result of [`Client::create_entry`].
#[derive(Debug, Clone)]
pub struct CreatedEntry {
    pub post_id: String,
    /// The final stored slug — may differ from what was submitted (server
    /// appends `-2`, `-3`… on per-author collisions).
    pub slug: Option<String>,
    /// Echoed back only when a title was set.
    pub title: Option<String>,
}

/// What an edit does to an entry's title (v0.8.4 § Edit Entry).
///
/// Removing a title and leaving it alone are different operations: omitting
/// `title` keeps the current one, whereas sending `""` removes it. A plain
/// `Option<String>` cannot say both, so [`EntryEdit::title`] carries an
/// `Option<TitleEdit>`: `None` omits the field, `Some(TitleEdit::Remove)` sends
/// the empty string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TitleEdit {
    /// Replace the title with this text (max 100 characters).
    Set(String),
    /// Drop the entry's title. Serializes as `""`, which is what the server
    /// reads as a removal, not `null` and not an omitted field.
    Remove,
}

impl TitleEdit {
    /// The exact string this edit puts on the wire: the new title, or `""` for
    /// [`TitleEdit::Remove`].
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            TitleEdit::Set(title) => title,
            TitleEdit::Remove => "",
        }
    }

    /// Whether this edit removes the title rather than setting one. An empty
    /// [`TitleEdit::Set`] counts, since it puts the same `""` on the wire.
    #[must_use]
    pub fn is_remove(&self) -> bool {
        self.as_str().is_empty()
    }
}

impl Serialize for TitleEdit {
    fn serialize<S: Serializer>(&self, ser: S) -> std::result::Result<S::Ok, S::Error> {
        ser.serialize_str(self.as_str())
    }
}

/// Partial edit body for [`Client::edit_entry`] (`PATCH /v1/posts/:id`,
/// v0.8.4 § Edit Entry).
///
/// Every field is optional and only what is sent changes, so build one from
/// [`Default`] and fill in just the fields the user touched. `None` leaves a
/// field alone; sending nothing at all is a `400`.
///
/// Two fields separate "leave it" from "clear it":
/// - `title`: `None` keeps the current title, `Some(TitleEdit::Remove)` sends
///   `""` and removes it.
/// - `content_warning`: `None` keeps the current warning, `Some(String::new())`
///   sends `""` and removes it (v0.9.0 § Edit Entry).
/// - `attachments`: `None` keeps the current attachments, `Some(Vec::new())`
///   sends `[]` and removes them. A non-empty list replaces the whole set, and
///   since v0.8.10 may hold only one, audio (§ Edit Entry). An entry that
///   already carries an image keeps it as long as `attachments` is left `None`:
///   sending the image back is what draws the `400`.
///
/// `topics` likewise replaces the existing list wholesale.
///
/// There is deliberately no `slug` field. The slug is frozen once an entry is
/// published so share links keep working, and sending one is a `400`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EntryEdit {
    /// Replacement content (markdown), max 32,768 characters. Blanking it is
    /// rejected client-side; an entry needs a body, use `delete_entry` instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,

    /// Replacement title, or its removal. See [`TitleEdit`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<TitleEdit>,

    /// Replacement topic list, max 3, lowercase.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topics: Option<Vec<String>>,

    /// Whether the entry is visible without login.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_public: Option<bool>,

    /// NSFW flag. The spec field is literally `isNSFW`, unlike every other
    /// camelCase field. Not the same thing as
    /// [`content_warning`](Self::content_warning).
    #[serde(rename = "isNSFW", skip_serializing_if = "Option::is_none")]
    pub is_nsfw: Option<bool>,

    /// Replacement content warning, max 60 characters (v0.9.0 § Edit Entry).
    /// `Some(String::new())` puts `""` on the wire, which removes the warning;
    /// `None` leaves the current one alone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_warning: Option<String>,

    /// Replacement attachment list. `Some(Vec::new())` removes them all. Audio
    /// only, max one; see the type docs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<Attachment>>,

    /// The entry's event (v0.9.8 § Edit Entry): [`Patch::Set`] replaces it,
    /// [`Patch::Clear`] sends `null` and removes it, [`Patch::Skip`] leaves it.
    /// A start in the past is accepted only if it is the entry's current one,
    /// which the caller knows and this type does not. Attendees are notified
    /// when the start moves or the event is removed.
    #[serde(skip_serializing_if = "Patch::is_skip")]
    pub event: Patch<Event>,
}

impl EntryEdit {
    /// The edit as sent: the server-managed `events` topic is never part of a
    /// replacement topic list (§ Create Entry), however it got there.
    fn normalized(&self) -> Self {
        let mut edit = self.clone();
        if let Some(topics) = &mut edit.topics {
            *topics = without_events_topic(topics);
        }
        if let Patch::Set(event) = &mut edit.event {
            *event = event.trimmed();
        }
        edit
    }

    /// Whether this edit would send no fields at all. The server answers `400`
    /// to an empty body, so [`Client::edit_entry`] rejects one up front rather
    /// than spending a rate-limit token on a certain failure.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.content.is_none()
            && self.title.is_none()
            && self.topics.is_none()
            && self.is_public.is_none()
            && self.is_nsfw.is_none()
            && self.content_warning.is_none()
            && self.attachments.is_none()
            && self.event.is_skip()
    }
}

/// Title length check, shared with guild-thread creation. An empty title is
/// accepted: on an edit it is how a title is removed (v0.8.4 § Edit Entry).
pub(crate) fn validate_title(title: &str) -> Result<()> {
    if text_len(title) > MAX_TITLE_LEN {
        return Err(ApiError::Config(format!(
            "title exceeds {MAX_TITLE_LEN} characters"
        )));
    }
    Ok(())
}

pub(crate) fn validate_slug(s: &str) -> Result<()> {
    if s.is_empty() {
        return Err(ApiError::Config("slug cannot be empty".into()));
    }
    if text_len(s) > MAX_SLUG_LEN {
        return Err(ApiError::Config(format!(
            "slug exceeds {MAX_SLUG_LEN} characters"
        )));
    }
    if !s
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err(ApiError::Config(
            "slug must be lowercase a-z, 0-9, or hyphen".into(),
        ));
    }
    if s.starts_with('_') {
        return Err(ApiError::Config(
            "slug cannot start with underscore (server-reserved)".into(),
        ));
    }
    if RESERVED_SLUGS.contains(&s) {
        return Err(ApiError::Config(format!(
            "slug {s:?} is reserved by the server"
        )));
    }
    Ok(())
}

/// Content check on its own, so an edit that only changes the content does not
/// have to invent a topic list to validate against.
pub(crate) fn validate_content(content: &str) -> Result<()> {
    if content.trim().is_empty() {
        return Err(ApiError::Config("content cannot be empty".into()));
    }
    if text_len(content) > MAX_CONTENT_LEN {
        return Err(ApiError::Config(format!(
            "content exceeds {MAX_CONTENT_LEN} characters"
        )));
    }
    Ok(())
}

/// The topic rules § Create Entry states, on their own: "max 3, must be
/// lowercase". Shared by entries, guild threads and notes, and by the compose
/// screen, so the form and the request cannot disagree.
///
/// Only what the spec says is checked. This used to allow `[a-z0-9_]` alone,
/// a rule of the client's own that refused `hip-hop` and `café` and, worse,
/// locked the edit of any post that already carried such a topic. Anything the
/// server dislikes beyond case surfaces as its own error.
pub fn validate_topics(topics: &[String]) -> Result<()> {
    if topics.len() > MAX_TOPICS {
        return Err(ApiError::Config(format!(
            "at most {MAX_TOPICS} topics allowed"
        )));
    }
    if let Some(t) = topics.iter().find(|t| t.chars().any(char::is_uppercase)) {
        return Err(ApiError::Config(format!("topic {t:?} must be lowercase")));
    }
    Ok(())
}

/// Content-warning length check (v0.9.0 § Create Entry, § Edit Entry). An
/// empty warning passes: on an edit it is how the warning is removed.
///
/// Counted in UTF-16 code units, the `.length` a JavaScript server sees, rather
/// than in Unicode scalars. The two agree except for characters outside the
/// Basic Multilingual Plane (most emoji), which are one scalar but two units;
/// the unit count is never the smaller, so this cannot pass a warning the
/// server's own count would refuse.
pub fn validate_content_warning(cw: &str) -> Result<()> {
    if text_len(cw) > MAX_CONTENT_WARNING_LEN {
        return Err(ApiError::Config(format!(
            "content warning exceeds {MAX_CONTENT_WARNING_LEN} characters"
        )));
    }
    Ok(())
}

/// Both checks together, for the create paths that always send content and
/// topics as a pair.
pub(crate) fn validate_content_topics(content: &str, topics: &[String]) -> Result<()> {
    validate_content(content)?;
    validate_topics(topics)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateEntryResponse {
    post_id: String,
    #[serde(default)]
    slug: Option<String>,
    #[serde(default)]
    title: Option<String>,
}

/// `PATCH /v1/posts/:id` answers with the id alone, not the updated entry.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EditEntryResponse {
    post_id: String,
}

fn clamp_limit(limit: Option<u32>) -> u32 {
    limit.unwrap_or(DEFAULT_PAGE_LIMIT).clamp(1, MAX_PAGE_LIMIT)
}

/// The query for `GET /v1/posts`. `jukebox` is `None` for the ordinary feed,
/// `Some(None)` for every track, and `Some(Some(genre))` for one genre.
fn feed_query(
    cursor: Option<&str>,
    limit: Option<u32>,
    jukebox: Option<Option<String>>,
) -> Vec<(&'static str, String)> {
    let mut query: Vec<(&'static str, String)> = vec![("limit", clamp_limit(limit).to_string())];
    if let Some(c) = cursor {
        query.push(("cursor", c.to_string()));
    }
    match jukebox {
        None => {}
        // `genre` implies `audio=1`; sending both is harmless and says what is
        // meant even to a server that read the two separately.
        Some(genre) => {
            query.push(("audio", "1".to_string()));
            if let Some(g) = genre {
                query.push(("genre", g));
            }
        }
    }
    query
}

/// A genre the way § List Entries compares them: lower case, with each run of
/// whitespace as one hyphen. `None` for a blank genre.
#[must_use]
pub fn normalize_genre(genre: &str) -> Option<String> {
    let g = genre
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
        .to_lowercase();
    (!g.is_empty()).then_some(g)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_limit_counts_utf16_units_so_emoji_count_twice() {
        // 51 rockets: 51 characters, 102 UTF-16 units. Under the 100-character
        // title limit by one reading, over it by the one a JavaScript server
        // uses, so it is refused before it costs a create token.
        let rockets = "\u{1F680}".repeat(51);
        assert_eq!(crate::types::text_len(&rockets), 102);
        assert!(validate_title(&rockets).is_err());
        assert!(validate_title(&"\u{1F680}".repeat(50)).is_ok());
        assert!(validate_content(&"\u{1F680}".repeat(16_385)).is_err());
        assert!(validate_content(&"\u{1F680}".repeat(16_384)).is_ok());
    }

    #[test]
    fn the_feed_query_asks_for_audio_only_on_the_jukebox() {
        let feed = feed_query(Some("c1"), None, None);
        assert_eq!(
            feed,
            vec![("limit", "20".to_string()), ("cursor", "c1".to_string())]
        );

        let all_tracks = feed_query(None, Some(50), Some(None));
        assert_eq!(
            all_tracks,
            vec![("limit", "50".to_string()), ("audio", "1".to_string())]
        );

        let ambient = feed_query(None, None, Some(Some("ambient".into())));
        assert!(ambient.contains(&("audio", "1".to_string())));
        assert!(ambient.contains(&("genre", "ambient".to_string())));
    }

    #[test]
    fn genres_compare_the_way_the_server_says() {
        assert_eq!(normalize_genre("Hip Hop").as_deref(), Some("hip-hop"));
        assert_eq!(normalize_genre("  lo   fi ").as_deref(), Some("lo-fi"));
        assert_eq!(normalize_genre("ambient").as_deref(), Some("ambient"));
        assert_eq!(normalize_genre("   "), None);
    }

    #[test]
    fn clamp_limit_uses_default_when_absent() {
        assert_eq!(clamp_limit(None), DEFAULT_PAGE_LIMIT);
    }

    #[test]
    fn clamp_limit_enforces_ceiling() {
        assert_eq!(clamp_limit(Some(9999)), MAX_PAGE_LIMIT);
    }

    #[test]
    fn clamp_limit_enforces_floor() {
        assert_eq!(clamp_limit(Some(0)), 1);
    }

    #[test]
    fn clamp_limit_passes_valid_through() {
        assert_eq!(clamp_limit(Some(25)), 25);
    }

    #[test]
    fn create_entry_body_uses_spec_field_names() {
        let body = NewEntry {
            content: "hi".into(),
            topics: vec!["music".to_string()],
            is_public: true,
            is_nsfw: true,
            ..Default::default()
        };
        let s = serde_json::to_string(&body).unwrap();
        assert!(s.contains(r#""content":"hi""#));
        assert!(s.contains(r#""topics":["music"]"#));
        assert!(s.contains(r#""isPublic":true"#));
        assert!(s.contains(r#""isNSFW":true"#));
        // Optional fields omitted when None.
        assert!(!s.contains(r#""title""#));
        assert!(!s.contains(r#""slug""#));
        assert!(
            !s.contains(r#""attachments""#),
            "an entry with no track says nothing about attachments"
        );
    }

    #[test]
    fn create_entry_body_carries_an_audio_attachment() {
        let track = Attachment::audio("https://youtu.be/abc", "Artist", "Title", "synthwave");
        let body = NewEntry {
            content: "hi".into(),
            attachments: vec![track],
            ..Default::default()
        };
        let v: serde_json::Value = serde_json::to_value(&body).unwrap();
        assert_eq!(v["attachments"][0]["type"], "audio");
        assert_eq!(v["attachments"][0]["src"], "https://youtu.be/abc");
        assert_eq!(v["attachments"][0]["origin"], "youtube");
        assert_eq!(v["attachments"][0]["genre"], "synthwave");
    }

    #[test]
    fn create_entry_body_includes_title_and_slug_when_set() {
        let body = NewEntry {
            content: "hi".into(),
            title: Some("My Title".into()),
            slug: Some("my-title".into()),
            ..Default::default()
        };
        let s = serde_json::to_string(&body).unwrap();
        assert!(s.contains(r#""title":"My Title""#));
        assert!(s.contains(r#""slug":"my-title""#));
    }

    #[test]
    fn create_entry_response_decodes_with_optional_fields() {
        let r: CreateEntryResponse =
            serde_json::from_str(r#"{"postId":"p1","slug":"hello","title":"Hello"}"#).unwrap();
        assert_eq!(r.post_id, "p1");
        assert_eq!(r.slug.as_deref(), Some("hello"));
        assert_eq!(r.title.as_deref(), Some("Hello"));
    }

    #[test]
    fn create_entry_response_decodes_minimal() {
        let r: CreateEntryResponse = serde_json::from_str(r#"{"postId":"p1"}"#).unwrap();
        assert_eq!(r.post_id, "p1");
        assert!(r.slug.is_none());
        assert!(r.title.is_none());
    }

    #[test]
    fn validate_slug_accepts_lowercase_alnum_hyphen() {
        assert!(validate_slug("hello-world-2026").is_ok());
    }

    #[test]
    fn validate_slug_rejects_uppercase() {
        assert!(validate_slug("Hello").is_err());
    }

    #[test]
    fn validate_slug_rejects_underscore_prefix() {
        assert!(validate_slug("_internal").is_err());
    }

    #[test]
    fn validate_slug_rejects_reserved() {
        assert!(validate_slug("admin").is_err());
        assert!(validate_slug("new").is_err());
    }

    #[test]
    fn validate_slug_rejects_overlong() {
        let big = "x".repeat(MAX_SLUG_LEN + 1);
        assert!(validate_slug(&big).is_err());
    }

    #[test]
    fn entry_decodes_with_title_and_slug() {
        let raw = r#"{
            "postId": "abc",
            "authorId": "u",
            "authorUsername": "a",
            "content": "hi",
            "title": "Hello",
            "slug": "hello"
        }"#;
        let e: crate::Entry = serde_json::from_str(raw).unwrap();
        assert_eq!(e.title.as_deref(), Some("Hello"));
        assert_eq!(e.slug.as_deref(), Some("hello"));
    }

    #[test]
    fn validate_rejects_empty_content() {
        let r = validate_content_topics("   ", &[]);
        assert!(matches!(r, Err(ApiError::Config(_))));
    }

    #[test]
    fn validate_rejects_overlong_content() {
        let big = "x".repeat(MAX_CONTENT_LEN + 1);
        let r = validate_content_topics(&big, &[]);
        assert!(matches!(r, Err(ApiError::Config(_))));
    }

    #[test]
    fn validate_rejects_too_many_topics() {
        let topics = vec!["a".into(), "b".into(), "c".into(), "d".into()];
        let r = validate_content_topics("ok", &topics);
        assert!(matches!(r, Err(ApiError::Config(_))));
    }

    #[test]
    fn validate_rejects_uppercase_topic() {
        let topics = vec!["Music".into()];
        let r = validate_content_topics("ok", &topics);
        assert!(matches!(r, Err(ApiError::Config(_))));
    }

    #[test]
    fn validate_accepts_any_lowercase_topic() {
        // § Create Entry: "must be lowercase", and nothing more.
        let topics = vec!["retro_music".into(), "hip-hop".into(), "café".into()];
        assert!(validate_content_topics("ok", &topics).is_ok());
        assert!(validate_topics(&["sci-fi".into(), "2026".into()]).is_ok());
        assert!(validate_topics(&["Café".into()]).is_err());
    }

    #[test]
    fn split_validators_check_one_field_each() {
        // An edit validates only what it is actually sending.
        assert!(validate_content("ok").is_ok());
        assert!(matches!(validate_content("   "), Err(ApiError::Config(_))));
        let big = "x".repeat(MAX_CONTENT_LEN + 1);
        assert!(matches!(validate_content(&big), Err(ApiError::Config(_))));

        assert!(validate_topics(&[]).is_ok());
        assert!(validate_topics(&["music".to_string()]).is_ok());
        let too_many: Vec<String> = vec!["a".into(), "b".into(), "c".into(), "d".into()];
        assert!(matches!(
            validate_topics(&too_many),
            Err(ApiError::Config(_))
        ));
        let shouty: Vec<String> = vec!["Music".into()];
        assert!(matches!(validate_topics(&shouty), Err(ApiError::Config(_))));
    }

    #[test]
    fn empty_title_validates_because_it_removes_the_title() {
        assert!(validate_title("").is_ok());
    }

    #[test]
    fn title_edit_reports_what_it_puts_on_the_wire() {
        assert_eq!(TitleEdit::Set("Hello".into()).as_str(), "Hello");
        assert_eq!(TitleEdit::Remove.as_str(), "");
        assert!(TitleEdit::Remove.is_remove());
        assert!(TitleEdit::Set(String::new()).is_remove());
        assert!(!TitleEdit::Set("Hello".into()).is_remove());
    }

    #[test]
    fn entry_edit_default_sends_nothing_and_is_empty() {
        let edit = EntryEdit::default();
        assert!(edit.is_empty());
        assert_eq!(serde_json::to_string(&edit).unwrap(), "{}");
    }

    #[test]
    fn entry_edit_sends_only_the_fields_that_are_set() {
        let edit = EntryEdit {
            content: Some("corrected".into()),
            ..Default::default()
        };
        assert!(!edit.is_empty());
        assert_eq!(
            serde_json::to_string(&edit).unwrap(),
            r#"{"content":"corrected"}"#
        );
    }

    #[test]
    fn entry_edit_serializes_every_field_with_spec_names() {
        let edit = EntryEdit {
            content: Some("body".into()),
            title: Some(TitleEdit::Set("New Title".into())),
            topics: Some(vec!["music".into()]),
            is_public: Some(true),
            is_nsfw: Some(false),
            content_warning: Some("spiders".into()),
            // § Edit Entry: "Audio only", so the one kind an edit can send.
            attachments: Some(vec![Attachment::audio(
                "https://youtu.be/abc",
                "Artist",
                "Title",
                "synthwave",
            )]),
            event: Patch::Clear,
        };
        let v: serde_json::Value = serde_json::to_value(&edit).unwrap();
        assert_eq!(v["content"], "body");
        assert!(v["event"].is_null() && v.as_object().unwrap().contains_key("event"));
        assert_eq!(v["title"], "New Title");
        assert_eq!(v["topics"][0], "music");
        assert_eq!(v["isPublic"], true);
        assert_eq!(v["isNSFW"], false);
        assert_eq!(v["contentWarning"], "spiders");
        assert_eq!(v["attachments"][0]["type"], "audio");
        assert_eq!(v["attachments"][0]["src"], "https://youtu.be/abc");
        assert!(validate_write_attachments(edit.attachments.as_deref().unwrap()).is_ok());
    }

    #[test]
    fn entry_edit_distinguishes_removing_a_title_from_leaving_it() {
        // Removal is the empty string, never null and never an omitted field.
        let remove = EntryEdit {
            title: Some(TitleEdit::Remove),
            ..Default::default()
        };
        assert_eq!(serde_json::to_string(&remove).unwrap(), r#"{"title":""}"#);
        assert!(!remove.is_empty());

        let leave_alone = EntryEdit {
            content: Some("c".into()),
            ..Default::default()
        };
        let v: serde_json::Value = serde_json::to_value(&leave_alone).unwrap();
        assert!(!v.as_object().unwrap().contains_key("title"));
    }

    #[test]
    fn entry_edit_distinguishes_clearing_attachments_from_leaving_them() {
        let clear = EntryEdit {
            attachments: Some(Vec::new()),
            ..Default::default()
        };
        assert!(!clear.is_empty());
        assert_eq!(
            serde_json::to_string(&clear).unwrap(),
            r#"{"attachments":[]}"#
        );

        let leave_alone = EntryEdit {
            content: Some("c".into()),
            ..Default::default()
        };
        let v: serde_json::Value = serde_json::to_value(&leave_alone).unwrap();
        assert!(!v.as_object().unwrap().contains_key("attachments"));
    }

    #[test]
    fn entry_edit_never_sends_a_slug() {
        // The slug is frozen once published and sending one is a 400, so the
        // body type has no field for it at all.
        let edit = EntryEdit {
            content: Some("c".into()),
            title: Some(TitleEdit::Set("t".into())),
            topics: Some(vec!["music".into()]),
            is_public: Some(true),
            is_nsfw: Some(true),
            content_warning: Some(String::new()),
            attachments: Some(Vec::new()),
            event: Patch::Clear,
        };
        let v: serde_json::Value = serde_json::to_value(&edit).unwrap();
        assert!(!v.as_object().unwrap().contains_key("slug"));
        assert!(
            !v.as_object().unwrap().contains_key("repliesDisabled"),
            "fixed once published, so an edit never sends it"
        );
    }

    #[test]
    fn create_entry_body_sends_a_content_warning_only_when_set() {
        let body = NewEntry {
            content: "hi".into(),
            content_warning: Some("spiders".into()),
            ..Default::default()
        };
        let v: serde_json::Value = serde_json::to_value(&body).unwrap();
        assert_eq!(v["contentWarning"], "spiders");

        let none = NewEntry {
            content_warning: None,
            ..body
        };
        let v: serde_json::Value = serde_json::to_value(&none).unwrap();
        assert!(!v.as_object().unwrap().contains_key("contentWarning"));
    }

    fn listening_party() -> Event {
        Event {
            title: "Listening party".into(),
            location: None,
            link: None,
            start_at: time::macros::datetime!(2026-12-24 19:00 UTC),
            end_at: None,
            utc_offset_minutes: 60,
        }
    }

    #[test]
    fn a_new_entry_sends_replies_disabled_and_its_event_only_when_set() {
        let plain = NewEntry {
            content: "hi".into(),
            ..Default::default()
        };
        let v = serde_json::to_value(&plain).unwrap();
        assert!(v.get("repliesDisabled").is_none());
        assert!(v.get("event").is_none());

        let full = NewEntry {
            content: "hi".into(),
            replies_disabled: true,
            event: Some(listening_party()),
            ..Default::default()
        };
        let v = serde_json::to_value(&full).unwrap();
        assert_eq!(v["repliesDisabled"], true);
        assert_eq!(v["event"]["title"], "Listening party");
        assert_eq!(v["event"]["utcOffsetMinutes"], 60);
    }

    #[test]
    fn normalizing_a_new_entry_drops_blanks_and_the_events_topic() {
        let now = time::macros::datetime!(2026-12-20 12:00 UTC);
        let entry = NewEntry {
            content: "hi".into(),
            title: Some("  ".into()),
            slug: Some(String::new()),
            content_warning: Some(" spiders ".into()),
            topics: vec!["music".into(), "events".into(), "art".into(), "film".into()],
            event: Some(listening_party()),
            ..Default::default()
        };
        let body = entry.normalized(now).unwrap();
        assert_eq!(body.title, None);
        assert_eq!(body.slug, None);
        assert_eq!(body.content_warning.as_deref(), Some("spiders"));
        assert_eq!(
            body.topics,
            vec!["music", "art", "film"],
            "events is the server's and does not count against the three"
        );
    }

    #[test]
    fn normalizing_a_new_entry_refuses_an_event_in_the_past() {
        let after = time::macros::datetime!(2026-12-25 12:00 UTC);
        let entry = NewEntry {
            content: "hi".into(),
            event: Some(listening_party()),
            ..Default::default()
        };
        assert!(entry.normalized(after).is_err());
    }

    #[test]
    fn an_entry_edit_replaces_or_removes_the_event() {
        let set = EntryEdit {
            event: Patch::Set(listening_party()),
            ..Default::default()
        };
        assert!(!set.is_empty());
        let v = serde_json::to_value(&set).unwrap();
        assert_eq!(v["event"]["title"], "Listening party");

        let clear = EntryEdit {
            event: Patch::Clear,
            ..Default::default()
        };
        assert!(!clear.is_empty());
        assert_eq!(serde_json::to_string(&clear).unwrap(), r#"{"event":null}"#);

        let keep = EntryEdit {
            content: Some("c".into()),
            ..Default::default()
        };
        let v = serde_json::to_value(&keep).unwrap();
        assert!(!v.as_object().unwrap().contains_key("event"));
        assert!(EntryEdit::default().is_empty());
    }

    #[test]
    fn an_entry_reads_replies_disabled_and_its_event() {
        let e: Entry = serde_json::from_str(
            r#"{"postId":"p1","authorId":"u","authorUsername":"a","content":"c",
                "topics":["music","events"],"repliesDisabled":true,
                "event":{"title":"Listening party","startAt":"2026-12-24T19:00:00.000Z","utcOffsetMinutes":60}}"#,
        )
        .unwrap();
        assert!(e.replies_disabled);
        assert_eq!(e.event, Some(listening_party()));

        // An unreadable event costs the event, not the entry.
        let e: Entry = serde_json::from_str(
            r#"{"postId":"p1","authorId":"u","authorUsername":"a","content":"c",
                "event":{"title":"x","startAt":"next tuesday"}}"#,
        )
        .unwrap();
        assert_eq!(e.post_id, "p1");
        assert_eq!(e.event, None);

        let e: Entry = serde_json::from_str(
            r#"{"postId":"p1","authorId":"u","authorUsername":"a","content":"c","event":null,"repliesDisabled":null}"#,
        )
        .unwrap();
        assert_eq!(e.event, None);
        assert!(!e.replies_disabled);
    }

    #[test]
    fn entry_edit_distinguishes_removing_a_content_warning_from_leaving_it() {
        let remove = EntryEdit {
            content_warning: Some(String::new()),
            ..Default::default()
        };
        assert!(!remove.is_empty());
        assert_eq!(
            serde_json::to_string(&remove).unwrap(),
            r#"{"contentWarning":""}"#
        );

        let leave_alone = EntryEdit {
            content: Some("c".into()),
            ..Default::default()
        };
        let v: serde_json::Value = serde_json::to_value(&leave_alone).unwrap();
        assert!(!v.as_object().unwrap().contains_key("contentWarning"));
    }

    #[test]
    fn content_warning_is_capped_at_sixty_characters() {
        assert!(validate_content_warning("").is_ok());
        assert!(validate_content_warning(&"w".repeat(MAX_CONTENT_WARNING_LEN)).is_ok());
        assert!(validate_content_warning(&"w".repeat(MAX_CONTENT_WARNING_LEN + 1)).is_err());
        // Counted in UTF-16 units, not bytes: `é` is one unit.
        assert!(validate_content_warning(&"é".repeat(MAX_CONTENT_WARNING_LEN)).is_ok());
        // An emoji outside the BMP is two units, as JavaScript's `.length`
        // counts it, so 31 of them are over the 60 limit.
        assert!(validate_content_warning(&"🕷".repeat(30)).is_ok());
        assert!(validate_content_warning(&"🕷".repeat(31)).is_err());
    }

    #[test]
    fn edit_entry_response_decodes() {
        let r: EditEntryResponse = serde_json::from_str(r#"{"postId":"p1"}"#).unwrap();
        assert_eq!(r.post_id, "p1");
    }

    #[test]
    fn flag_body_omits_an_absent_reason() {
        let s = serde_json::to_string(&FlagBody { reason: None }).unwrap();
        assert_eq!(s, "{}");
    }

    #[test]
    fn flag_body_sends_a_reason_when_given() {
        let s = serde_json::to_string(&FlagBody {
            reason: Some("spam"),
        })
        .unwrap();
        assert_eq!(s, r#"{"reason":"spam"}"#);
    }

    #[test]
    fn entry_flag_response_decodes_both_outcomes() {
        let fresh: FlagResponse =
            serde_json::from_str(r#"{"postId":"p1","flagId":"f1","flagged":true}"#).unwrap();
        assert!(fresh.flagged);
        assert!(fresh.is_new());
        assert_eq!(fresh.flag_id.as_deref(), Some("f1"));

        // A repeat report is a success, just a quieter one: 200, no flagId.
        let repeat: FlagResponse =
            serde_json::from_str(r#"{"postId":"p1","flagged":true,"alreadyFlagged":true}"#)
                .unwrap();
        assert!(repeat.flagged);
        assert!(!repeat.is_new());
        assert!(repeat.flag_id.is_none());
    }

    #[test]
    fn flag_reason_length_is_capped_before_sending() {
        assert!(validate_flag_reason(None).is_ok());
        let long = "x".repeat(501);
        assert!(matches!(
            validate_flag_reason(Some(&long)),
            Err(ApiError::Config(_))
        ));
    }
}
