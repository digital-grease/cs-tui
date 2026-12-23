//! Events on entries and guild threads, and attending them (v0.9.8 § Events).
//!
//! An entry or guild thread can carry one [`Event`]. It travels on the entry
//! itself (`Entry::event`), is set through Create Entry, Edit Entry and Create
//! Guild Thread, and an entry that has one carries the server-managed topic
//! [`EVENTS_TOPIC`]. Attending is its own small resource under
//! `/v1/posts/:id/attend`.
//!
//! Times are instants with a zone on the wire. `utcOffsetMinutes` is the
//! author's fixed offset, so a reader can be shown the time as the author wrote
//! it as well as in their own zone; daylight saving does not apply to it.
use reqwest::{Method, Url};
use serde::{Deserialize, Deserializer, Serialize};
use time::{OffsetDateTime, UtcOffset};

use crate::client::Client;
use crate::endpoint::EndpointKey;
use crate::error::{ApiError, Result};
use crate::types::{null_as_default, text_len};

/// The topic the server puts on every entry that has an event, and strips from
/// what a client sends (§ Create Entry). It is not the author's to choose, so
/// it is never sent and never counts against the three-topic limit.
pub const EVENTS_TOPIC: &str = "events";

/// Ceiling on an event's title (§ Events: "1-100 characters").
pub const MAX_EVENT_TITLE_LEN: usize = 100;
/// Ceiling on an event's free-text location.
pub const MAX_EVENT_LOCATION_LEN: usize = 100;
/// Ceiling on an event's link.
pub const MAX_EVENT_LINK_LEN: usize = 500;
/// Westernmost offset § Events accepts, in minutes east of UTC (UTC-12:00).
pub const MIN_UTC_OFFSET_MINUTES: i32 = -720;
/// Easternmost offset § Events accepts, in minutes east of UTC (UTC+14:00).
pub const MAX_UTC_OFFSET_MINUTES: i32 = 840;

const DEFAULT_PAGE_LIMIT: u32 = 20;
const MAX_PAGE_LIMIT: u32 = 50;

/// An event on an entry or guild thread (§ Events). The same shape is read
/// back on entries and sent on create and edit.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Event {
    /// Required, 1-100 characters.
    pub title: String,
    /// Optional free text, max 100 characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    /// Optional `https://` URL, max 500 characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// When it starts. Must be in the future when the event is created.
    #[serde(with = "time::serde::rfc3339")]
    pub start_at: OffsetDateTime,
    /// When it ends, if it has an end; after `start_at`.
    #[serde(
        default,
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub end_at: Option<OffsetDateTime>,
    /// The author's offset, minutes east of UTC, `-720..=840`. Required on the
    /// wire; a reply that leaves it out reads as UTC rather than failing.
    #[serde(default, deserialize_with = "null_as_default")]
    pub utc_offset_minutes: i32,
}

impl Event {
    /// The author's offset as a [`UtcOffset`]. Out-of-range values, which the
    /// server should never send, are clamped rather than dropped, so a bad
    /// offset skews a displayed time instead of hiding the event.
    #[must_use]
    pub fn author_offset(&self) -> UtcOffset {
        offset_from_minutes(self.utc_offset_minutes)
    }

    /// Whether people can still attend at `now`: until `end_at`, or until
    /// `start_at` when there is no end (§ Attendance Status, `open`).
    ///
    /// The server's `open` is the authority; this is for rendering before the
    /// attendance status has arrived, and for the entries a list shows
    /// without asking.
    #[must_use]
    pub fn is_open_at(&self, now: OffsetDateTime) -> bool {
        now < self.end_at.unwrap_or(self.start_at)
    }

    /// Whether the event has started by `now`.
    #[must_use]
    pub fn has_started_at(&self, now: OffsetDateTime) -> bool {
        now >= self.start_at
    }
}

/// The offset `minutes` east of UTC, clamped to what § Events accepts.
#[must_use]
pub fn offset_from_minutes(minutes: i32) -> UtcOffset {
    let m = minutes.clamp(MIN_UTC_OFFSET_MINUTES, MAX_UTC_OFFSET_MINUTES);
    // In range by construction: at most 14 hours, and hours and minutes share
    // a sign, which is what `from_hms` requires.
    UtcOffset::from_hms((m / 60) as i8, (m % 60) as i8, 0).unwrap_or(UtcOffset::UTC)
}

/// `offset` in whole minutes east of UTC, the unit `utcOffsetMinutes` uses.
#[must_use]
pub fn offset_minutes(offset: UtcOffset) -> i32 {
    offset.whole_minutes() as i32
}

impl Event {
    /// The event as it should be sent: title trimmed, and a blank location
    /// or link left off rather than sent as whitespace. The checks in
    /// [`validate_event`] measure the trimmed form, so this is what keeps the
    /// wire and the check in step.
    #[must_use]
    pub fn trimmed(&self) -> Self {
        let blank_to_none = |v: &Option<String>| {
            v.as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        };
        Self {
            title: self.title.trim().to_string(),
            location: blank_to_none(&self.location),
            link: blank_to_none(&self.link),
            ..self.clone()
        }
    }
}

/// Check an event against § Events before it is sent.
///
/// `now` is when the event is being created, for the "must be in the future"
/// rule. Pass `None` on an edit that keeps the existing start: § Edit Entry
/// accepts a past start "only if it is the entry's current one", and the
/// caller is the one who knows whether it changed.
pub fn validate_event(event: &Event, now: Option<OffsetDateTime>) -> Result<()> {
    let title = event.title.trim();
    if title.is_empty() {
        return Err(ApiError::Config("an event needs a title".into()));
    }
    if text_len(title) > MAX_EVENT_TITLE_LEN {
        return Err(ApiError::Config(format!(
            "event title exceeds {MAX_EVENT_TITLE_LEN} characters"
        )));
    }
    if let Some(location) = &event.location {
        if text_len(location) > MAX_EVENT_LOCATION_LEN {
            return Err(ApiError::Config(format!(
                "event location exceeds {MAX_EVENT_LOCATION_LEN} characters"
            )));
        }
    }
    if let Some(link) = &event.link {
        validate_event_link(link)?;
    }
    if let Some(end) = event.end_at {
        if end <= event.start_at {
            return Err(ApiError::Config(
                "an event has to end after it starts".into(),
            ));
        }
    }
    if !(MIN_UTC_OFFSET_MINUTES..=MAX_UTC_OFFSET_MINUTES).contains(&event.utc_offset_minutes) {
        return Err(ApiError::Config(
            "the event's UTC offset must be between -12:00 and +14:00".into(),
        ));
    }
    if let Some(now) = now {
        if event.start_at <= now {
            return Err(ApiError::Config(
                "a new event has to start in the future".into(),
            ));
        }
    }
    Ok(())
}

/// § Events: "`https://` URL, max 500 characters". Parsed rather than prefix
/// matched, so `https://` on its own, or a string that merely begins with the
/// scheme, does not pass for a link.
fn validate_event_link(link: &str) -> Result<()> {
    if text_len(link) > MAX_EVENT_LINK_LEN {
        return Err(ApiError::Config(format!(
            "event link exceeds {MAX_EVENT_LINK_LEN} characters"
        )));
    }
    let ok = Url::parse(link)
        .ok()
        .is_some_and(|u| u.scheme() == "https" && u.host_str().is_some_and(|h| !h.is_empty()));
    if !ok {
        return Err(ApiError::Config(
            "an event link has to be an https:// URL".into(),
        ));
    }
    Ok(())
}

/// Decode an entry's `event`, degrading to `None` on anything unexpected.
///
/// The event decorates the entry. An unreadable one (a shape from a later
/// spec, a time without a zone) must not cost the reader the entry, or with it
/// the whole feed page it arrived on, so it is logged and dropped instead.
pub(crate) fn lenient_event<'de, D>(deserializer: D) -> std::result::Result<Option<Event>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(raw.filter(serde_json::Value::is_object).and_then(|value| {
        serde_json::from_value(value)
            .map_err(|e| tracing::warn!(error = %e, "unreadable event on an entry; ignoring it"))
            .ok()
    }))
}

/// Whether you are going, how many are, and whether attending is still
/// possible (§ Attendance Status). Every attend endpoint answers with this.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Attendance {
    #[serde(default, deserialize_with = "null_as_default")]
    pub post_id: String,
    /// Whether the caller is attending.
    #[serde(default, deserialize_with = "null_as_default")]
    pub attending: bool,
    #[serde(default, deserialize_with = "null_as_default")]
    pub attendees_count: u32,
    /// Whether the caller can still attend: until `endAt`, or until `startAt`
    /// when the event has no end. `false` on an entry without an event.
    #[serde(default, deserialize_with = "null_as_default")]
    pub open: bool,
}

/// One person attending, from `GET /v1/posts/:id/attendees`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Attendee {
    #[serde(default, deserialize_with = "null_as_default")]
    pub user_id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub username: String,
    /// When they said they would come.
    #[serde(default, deserialize_with = "crate::types::lenient_time")]
    pub created_at: Option<OffsetDateTime>,
}

impl Client {
    /// `GET /v1/posts/:id/attend`, whether you are attending the entry's event
    /// and how many are (§ Attendance Status).
    ///
    /// Rate limit: 30/min.
    pub async fn attendance(&self, post_id: &str) -> Result<Attendance> {
        let path = format!("/v1/posts/{}/attend", crate::client::seg(post_id)?);
        self.request::<Attendance, ()>(EndpointKey::EventsAttendance, Method::GET, &path, &[], None)
            .await
    }

    /// `POST /v1/posts/:id/attend`, attend the entry's event (§ Attend).
    ///
    /// Answers `201` when you were added and `200` when you already were, both
    /// with the new status, so a repeat is harmless. The author is notified
    /// (`event_attending`) the first time only.
    ///
    /// Errors: `400` if the entry has no event, `409` once attendance has
    /// closed, `403` if the author has blocked you, `404` if the entry is gone.
    ///
    /// Rate limit: 10/min, 100/day.
    pub async fn attend(&self, post_id: &str) -> Result<Attendance> {
        let path = format!("/v1/posts/{}/attend", crate::client::seg(post_id)?);
        self.request::<Attendance, ()>(EndpointKey::EventsAttend, Method::POST, &path, &[], None)
            .await
    }

    /// `DELETE /v1/posts/:id/attend`, stop attending (§ Stop Attending).
    /// Always allowed, also after the event has closed.
    ///
    /// Rate limit: 10/min, 100/day, counted here in one budget with
    /// [`attend`](Client::attend).
    pub async fn unattend(&self, post_id: &str) -> Result<Attendance> {
        let path = format!("/v1/posts/{}/attend", crate::client::seg(post_id)?);
        self.request::<Attendance, ()>(EndpointKey::EventsAttend, Method::DELETE, &path, &[], None)
            .await
    }

    /// `GET /v1/posts/:id/attendees`, who is attending, earliest first
    /// (§ List Attendees). The cursor is a user id.
    ///
    /// Rate limit: 30/min.
    pub async fn list_attendees(
        &self,
        post_id: &str,
        cursor: Option<&str>,
        limit: Option<u32>,
    ) -> Result<(Vec<Attendee>, Option<String>)> {
        let limit = limit.unwrap_or(DEFAULT_PAGE_LIMIT).clamp(1, MAX_PAGE_LIMIT);
        let mut query: Vec<(&str, String)> = vec![("limit", limit.to_string())];
        if let Some(c) = cursor {
            query.push(("cursor", c.to_string()));
        }
        let path = format!("/v1/posts/{}/attendees", crate::client::seg(post_id)?);
        self.request_page(EndpointKey::EventsAttendees, Method::GET, &path, &query)
            .await
    }
}

/// Drop the server-managed [`EVENTS_TOPIC`] from a topic list before it is
/// sent. The server strips it anyway (§ Create Entry), and an entry with an
/// event already carries it, so an edit that round-trips the published list
/// would otherwise count it against the three-topic limit and be refused.
#[must_use]
pub fn without_events_topic(topics: &[String]) -> Vec<String> {
    topics
        .iter()
        .filter(|t| t.as_str() != EVENTS_TOPIC)
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    fn event() -> Event {
        Event {
            title: "Listening party".into(),
            location: Some("cIRC #music".into()),
            link: Some("https://example.com/party".into()),
            start_at: datetime!(2026-12-24 19:00 UTC),
            end_at: Some(datetime!(2026-12-24 22:00 UTC)),
            utc_offset_minutes: 60,
        }
    }

    #[test]
    fn the_documented_event_decodes() {
        let e: Event = serde_json::from_str(
            r#"{
                "title": "Listening party",
                "location": "cIRC #music",
                "link": "https://example.com/party",
                "startAt": "2026-12-24T19:00:00.000Z",
                "endAt": "2026-12-24T22:00:00.000Z",
                "utcOffsetMinutes": 60
            }"#,
        )
        .unwrap();
        assert_eq!(e, event());
        assert_eq!(e.author_offset(), UtcOffset::from_hms(1, 0, 0).unwrap());
    }

    #[test]
    fn an_event_with_only_its_required_fields_decodes() {
        let e: Event = serde_json::from_str(
            r#"{"title":"Meetup","startAt":"2026-12-24T19:00:00+01:00","utcOffsetMinutes":-330}"#,
        )
        .unwrap();
        assert_eq!(e.location, None);
        assert_eq!(e.end_at, None);
        assert_eq!(e.start_at, datetime!(2026-12-24 18:00 UTC));
        assert_eq!(e.author_offset(), UtcOffset::from_hms(-5, -30, 0).unwrap());
    }

    #[test]
    fn an_event_serializes_to_the_documented_shape() {
        let mut e = event();
        e.start_at = e.start_at.to_offset(UtcOffset::from_hms(1, 0, 0).unwrap());
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["title"], "Listening party");
        assert_eq!(v["startAt"], "2026-12-24T20:00:00+01:00");
        assert_eq!(v["endAt"], "2026-12-24T22:00:00Z");
        assert_eq!(v["utcOffsetMinutes"], 60);

        // Absent optionals stay off the wire.
        e.location = None;
        e.link = None;
        e.end_at = None;
        let v = serde_json::to_value(&e).unwrap();
        assert!(v.get("location").is_none());
        assert!(v.get("link").is_none());
        assert!(v.get("endAt").is_none());
    }

    #[test]
    fn validation_follows_the_events_section() {
        let now = datetime!(2026-12-20 12:00 UTC);
        assert!(validate_event(&event(), Some(now)).is_ok());

        let mut e = event();
        e.title = "   ".into();
        assert!(validate_event(&e, Some(now)).is_err(), "title required");

        let mut e = event();
        e.title = "x".repeat(101);
        assert!(validate_event(&e, Some(now)).is_err());

        let mut e = event();
        e.location = Some("x".repeat(101));
        assert!(validate_event(&e, Some(now)).is_err());

        for link in [
            "http://example.com",
            "https://",
            "example.com",
            "javascript:alert(1)",
        ] {
            let mut e = event();
            e.link = Some(link.into());
            assert!(validate_event(&e, Some(now)).is_err(), "{link}");
        }
        let mut e = event();
        e.link = Some(format!("https://example.com/{}", "a".repeat(500)));
        assert!(validate_event(&e, Some(now)).is_err(), "link too long");

        let mut e = event();
        e.end_at = Some(e.start_at);
        assert!(validate_event(&e, Some(now)).is_err(), "end after start");

        for offset in [-721, 841] {
            let mut e = event();
            e.utc_offset_minutes = offset;
            assert!(validate_event(&e, Some(now)).is_err(), "{offset}");
        }
        for offset in [-720, 0, 840] {
            let mut e = event();
            e.utc_offset_minutes = offset;
            assert!(validate_event(&e, Some(now)).is_ok(), "{offset}");
        }
    }

    #[test]
    fn a_past_start_is_refused_on_create_and_left_to_the_caller_on_edit() {
        let after = datetime!(2026-12-25 12:00 UTC);
        assert!(validate_event(&event(), Some(after)).is_err());
        assert!(validate_event(&event(), None).is_ok());
    }

    #[test]
    fn open_runs_until_the_end_or_else_the_start() {
        let e = event();
        assert!(e.is_open_at(datetime!(2026-12-24 20:00 UTC)), "underway");
        assert!(!e.is_open_at(datetime!(2026-12-24 22:00 UTC)), "over");
        let mut no_end = event();
        no_end.end_at = None;
        assert!(no_end.is_open_at(datetime!(2026-12-24 18:59 UTC)));
        assert!(!no_end.is_open_at(datetime!(2026-12-24 19:00 UTC)));
    }

    #[test]
    fn offsets_round_trip_and_clamp() {
        assert_eq!(offset_minutes(offset_from_minutes(-330)), -330);
        assert_eq!(offset_minutes(offset_from_minutes(345)), 345);
        assert_eq!(offset_minutes(offset_from_minutes(5000)), 840);
        assert_eq!(offset_minutes(offset_from_minutes(-5000)), -720);
    }

    #[test]
    fn attendance_decodes_the_documented_status() {
        let a: Attendance = serde_json::from_str(
            r#"{"postId":"abc123","attending":true,"attendeesCount":12,"open":true}"#,
        )
        .unwrap();
        assert_eq!(
            a,
            Attendance {
                post_id: "abc123".into(),
                attending: true,
                attendees_count: 12,
                open: true,
            }
        );
    }

    #[test]
    fn an_attendee_decodes() {
        let a: Attendee = serde_json::from_str(
            r#"{"userId":"uid","username":"someone","createdAt":"2026-12-05T12:00:00.000Z"}"#,
        )
        .unwrap();
        assert_eq!(a.username, "someone");
        assert!(a.created_at.is_some());
    }

    #[test]
    fn what_is_sent_is_what_was_checked() {
        let mut e = event();
        e.title = format!("{}    ", "x".repeat(100));
        e.location = Some("   ".into());
        e.link = Some(" https://example.com ".into());
        let t = e.trimmed();
        assert_eq!(t.title.len(), 100);
        assert_eq!(t.location, None);
        assert_eq!(t.link.as_deref(), Some("https://example.com"));
        assert!(validate_event(&t, None).is_ok());
    }

    #[test]
    fn the_events_topic_is_never_sent() {
        let topics = vec!["music".to_string(), EVENTS_TOPIC.to_string(), "art".into()];
        assert_eq!(without_events_topic(&topics), vec!["music", "art"]);
    }
}
