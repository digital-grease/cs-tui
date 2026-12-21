//! Events on entries (v0.9.8 § Events): how one reads in a list and on the
//! post screen, and how the compose screen turns typed times into one.
//!
//! An event's times are instants, and `utcOffsetMinutes` is the author's fixed
//! offset. The spec asks clients to show the time "at this offset as the
//! author wrote it, and in the reader's own zone as well", so the post screen
//! prints both whenever they differ. The reader's zone is the configured
//! `timezone`; without one this client does not know it, and says "UTC"
//! rather than calling UTC "your time".
use cs_api::Event;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use time::{Date, Month, OffsetDateTime, Time, UtcOffset};

use super::theme::Theme;

/// The marker an event carries in lists and on the post screen.
pub const EVENT_MARK: &str = "◆";

/// `t` as seen at `offset`, or as it is when that would fall outside the
/// years `time` can hold.
///
/// `OffsetDateTime::to_offset` panics there, and an event's start is anyone's
/// to choose: a post timed for the last minute of 9999 with an eastern offset
/// would otherwise take down every list that drew it.
fn at(t: OffsetDateTime, offset: UtcOffset) -> OffsetDateTime {
    t.checked_to_offset(offset).unwrap_or(t)
}

/// `UTC`, `UTC+01:00`, `UTC-05:30`.
#[must_use]
pub fn format_offset(offset: UtcOffset) -> String {
    if offset == UtcOffset::UTC {
        return "UTC".to_string();
    }
    format!("UTC{}", signed_offset(offset))
}

/// `+01:00`, `-05:30`, `+00:00`: the offset as the compose screen writes it
/// back into a field, which [`parse_event_time`] reads again.
fn signed_offset(offset: UtcOffset) -> String {
    let minutes = offset.whole_minutes();
    let sign = if minutes < 0 { '-' } else { '+' };
    let m = minutes.unsigned_abs();
    format!("{sign}{:02}:{:02}", m / 60, m % 60)
}

fn weekday_short(t: OffsetDateTime) -> String {
    t.weekday().to_string().chars().take(3).collect()
}

fn month_short(m: Month) -> String {
    m.to_string().chars().take(3).collect()
}

/// `Thu 24 Dec 2026`, or without the year when `with_year` is false.
fn format_day(t: OffsetDateTime, with_year: bool) -> String {
    let base = format!(
        "{} {} {}",
        weekday_short(t),
        t.day(),
        month_short(t.month())
    );
    if with_year {
        format!("{base} {}", t.year())
    } else {
        base
    }
}

fn format_clock(t: OffsetDateTime) -> String {
    format!("{:02}:{:02}", t.hour(), t.minute())
}

/// When the event runs, at `offset`: `Thu 24 Dec 2026, 19:00–22:00`, or
/// `Thu 24 Dec 2026, 23:00 – Fri 25 Dec, 01:00` across midnight, or just the
/// start when there is no end.
#[must_use]
pub fn format_span(event: &Event, offset: UtcOffset) -> String {
    let start = at(event.start_at, offset);
    let head = format!("{}, {}", format_day(start, true), format_clock(start));
    match event.end_at.map(|e| at(e, offset)) {
        None => head,
        Some(end) if end.date() == start.date() => format!("{head}–{}", format_clock(end)),
        Some(end) => format!(
            "{head} – {}, {}",
            format_day(end, end.year() != start.year()),
            format_clock(end)
        ),
    }
}

/// How far off the event is, or whether it is on or over.
#[must_use]
pub fn countdown(event: &Event, now: OffsetDateTime) -> String {
    if now < event.start_at {
        let secs = (event.start_at - now).whole_seconds();
        return if secs < 60 {
            "starting now".to_string()
        } else if secs < 3_600 {
            format!("in {}m", secs / 60)
        } else if secs < 86_400 {
            format!("in {}h", secs / 3_600)
        } else {
            format!("in {}d", secs / 86_400)
        };
    }
    match event.end_at {
        Some(end) if now < end => "happening now".to_string(),
        Some(_) => "ended".to_string(),
        None => "started".to_string(),
    }
}

/// The one-line form a list shows under an entry that has an event:
/// `◆ Listening party · Thu 24 Dec 19:00 UTC+01:00 (13:00 yours) · in 4d`.
/// The author's time leads, as § Events asks; the reader's own clock time
/// follows when their configured zone (`reader`) differs. Short on purpose;
/// the post screen has the rest.
#[must_use]
pub fn list_summary(event: &Event, now: OffsetDateTime, reader: Option<UtcOffset>) -> String {
    let offset = event.author_offset();
    let start = at(event.start_at, offset);
    let day = format_day(start, start.year() != at(now, offset).year());
    let yours = match reader.filter(|r| *r != offset) {
        Some(r) => {
            let local = at(event.start_at, r);
            let day = if local.date() == start.date() {
                String::new()
            } else {
                format!("{} ", format_day(local, false))
            };
            format!(" ({day}{} yours)", format_clock(local))
        }
        None => String::new(),
    };
    format!(
        "{EVENT_MARK} {} · {day} {} {}{yours} · {}",
        super::text::first_line_truncated(&event.title, 60),
        format_clock(start),
        format_offset(offset),
        countdown(event, now)
    )
}

/// The list line for an event, styled, with the reader's zone from the
/// config. See [`list_summary`].
#[must_use]
pub fn list_line(event: &Event, now: OffsetDateTime, theme: &Theme) -> Line<'static> {
    let rt = crate::config::get();
    let reader = rt.tz_configured.then_some(rt.tz_offset);
    Line::from(Span::styled(
        list_summary(event, now, reader),
        theme.accent_style(),
    ))
}

/// An instant for a sentence, in the reader's zone and labelled with it:
/// `Thu 24 Dec 2026, 13:00 UTC-05:00`, or `… UTC` when no zone is configured,
/// which is then what the time is in.
#[must_use]
pub fn format_instant(t: OffsetDateTime, reader: Option<UtcOffset>) -> String {
    let offset = reader.unwrap_or(UtcOffset::UTC);
    let local = at(t, offset);
    format!(
        "{}, {} {}",
        format_day(local, true),
        format_clock(local),
        format_offset(offset)
    )
}

/// The event block on the post screen, without the attendance lines the
/// screen appends itself: title, when (as the author wrote it, and in the
/// reader's zone when that differs), where and link.
///
/// `reader` is the reader's offset when they configured one, `None` when this
/// client does not know their zone.
#[must_use]
pub fn detail_lines(
    event: &Event,
    now: OffsetDateTime,
    reader: Option<UtcOffset>,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let author = event.author_offset();
    let label = |text: &'static str| Span::styled(text, theme.muted_style());
    let mut lines = vec![Line::from(vec![
        Span::styled(
            format!("{EVENT_MARK} event  "),
            theme.accent_style().add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            event.title.trim().to_string(),
            theme.accent_style().add_modifier(Modifier::BOLD),
        ),
    ])];
    lines.push(Line::from(vec![
        label("  when   "),
        Span::styled(
            format!("{} {}", format_span(event, author), format_offset(author)),
            theme.base(),
        ),
        Span::styled(format!(" · {}", countdown(event, now)), theme.muted_style()),
    ]));
    // The reader's own zone, when it is not the author's. Unconfigured, the
    // honest label is UTC: this client cannot see the reader's clock.
    let (other, other_label) = match reader {
        Some(r) => (r, format!("your time ({})", format_offset(r))),
        None => (UtcOffset::UTC, "in UTC".to_string()),
    };
    if other != author {
        lines.push(Line::from(vec![
            label("         "),
            Span::styled(format_span(event, other), theme.base()),
            Span::styled(format!(" {other_label}"), theme.muted_style()),
        ]));
    }
    if let Some(location) = event
        .location
        .as_deref()
        .map(str::trim)
        .filter(|l| !l.is_empty())
    {
        lines.push(Line::from(vec![
            label("  where  "),
            Span::styled(location.to_string(), theme.base()),
        ]));
    }
    if let Some(link) = event
        .link
        .as_deref()
        .map(str::trim)
        .filter(|l| !l.is_empty())
    {
        lines.push(Line::from(vec![
            label("  link   "),
            Span::styled(link.to_string(), theme.base()),
        ]));
    }
    lines
}

/// Parse a typed start time: `YYYY-MM-DD HH:MM`, optionally followed by a
/// UTC offset (`+01:00`, `-0500`, `+5`, `utc`, `Z`). A `T` may stand in for
/// the space, and the offset may be attached (`2026-12-24T19:00+01:00`).
///
/// Without an offset `default` is used, which is the configured timezone.
/// With neither, the time is refused rather than guessed: the event goes out
/// to everyone, and a wrong guess is a wrong time on every screen.
pub fn parse_event_time(input: &str, default: Option<UtcOffset>) -> Result<OffsetDateTime, String> {
    let (date, time, offset) = split_datetime(input)?;
    let date = date.ok_or_else(|| {
        "a start needs a date: YYYY-MM-DD HH:MM, e.g. 2026-12-24 19:00".to_string()
    })?;
    let offset = offset.or(default).ok_or_else(|| {
        "add the UTC offset, e.g. 2026-12-24 19:00 -05:00 (or set timezone in the config)"
            .to_string()
    })?;
    in_range(date.with_time(time).assume_offset(offset))
}

/// Refuse a typed time whose instant falls outside what `time` can hold, so
/// nothing later has to convert it between offsets and panic.
fn in_range(t: OffsetDateTime) -> Result<OffsetDateTime, String> {
    t.checked_to_offset(UtcOffset::UTC)
        .map(|_| t)
        .ok_or_else(|| "that date is out of range".to_string())
}

/// Parse a typed end time against the parsed `start`.
///
/// The full form works as for the start, defaulting to the start's offset.
/// A bare `HH:MM` means that time on the start's day, at the start's offset,
/// or on the next day when it is not after the start, so `23:00` to `01:00`
/// reads as the party it is.
pub fn parse_event_end(input: &str, start: OffsetDateTime) -> Result<OffsetDateTime, String> {
    let (date, time, offset) = split_datetime(input)?;
    let offset = offset.unwrap_or_else(|| start.offset());
    match date {
        Some(date) => in_range(date.with_time(time).assume_offset(offset)),
        None => {
            let local_start = start
                .checked_to_offset(offset)
                .ok_or_else(|| "that end time is out of range".to_string())?;
            let same_day = in_range(local_start.date().with_time(time).assume_offset(offset))?;
            if same_day > start {
                Ok(same_day)
            } else {
                local_start
                    .date()
                    .next_day()
                    .ok_or_else(|| "that end time is out of range".to_string())
                    .and_then(|d| in_range(d.with_time(time).assume_offset(offset)))
            }
        }
    }
}

/// Split `[date] time [offset]` into its parts. The date is optional so the
/// end field can take a bare time.
fn split_datetime(input: &str) -> Result<(Option<Date>, Time, Option<UtcOffset>), String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("empty time".to_string());
    }
    // `2026-12-24T19:00` reads like `2026-12-24 19:00`.
    let normalised = match input.find('T') {
        Some(i) if i == 10 => format!("{} {}", &input[..i], &input[i + 1..]),
        _ => input.to_string(),
    };
    let mut tokens: Vec<String> = normalised.split_whitespace().map(str::to_string).collect();
    let date = match tokens.first() {
        Some(t) if t.len() >= 8 && t.matches('-').count() == 2 && !t.starts_with('-') => {
            Some(parse_date(&tokens.remove(0))?)
        }
        _ => None,
    };
    let Some(time_token) = (!tokens.is_empty()).then(|| tokens.remove(0)) else {
        return Err("add a time of day, HH:MM".to_string());
    };
    // An offset attached to the time: `19:00+01:00`, `19:00-0500`, `19:00Z`.
    let (time_text, attached) = split_attached_offset(&time_token);
    let time = parse_clock(time_text)?;
    let mut offset_text: Option<String> = attached.map(str::to_string);
    if let Some(rest) = (!tokens.is_empty()).then(|| tokens.join("")) {
        if offset_text.is_some() {
            return Err(format!("couldn't read {input:?} as a date and time"));
        }
        offset_text = Some(rest);
    }
    let offset = match offset_text {
        None => None,
        Some(text) => Some(parse_offset_text(&text).ok_or_else(|| {
            format!("couldn't read {text:?} as a UTC offset (try +01:00 or -05:00)")
        })?),
    };
    Ok((date, time, offset))
}

fn split_attached_offset(token: &str) -> (&str, Option<&str>) {
    if let Some(stripped) = token.strip_suffix('Z').or_else(|| token.strip_suffix('z')) {
        return (stripped, Some("utc"));
    }
    // Skip the first characters so a leading sign is never mistaken for an
    // offset; a clock is at least `H:MM`.
    match token
        .char_indices()
        .skip(3)
        .find(|(_, c)| *c == '+' || *c == '-')
    {
        Some((i, _)) => (&token[..i], Some(&token[i..])),
        None => (token, None),
    }
}

fn parse_offset_text(text: &str) -> Option<UtcOffset> {
    let lower = text.trim().to_ascii_lowercase();
    // `utc+1`, `gmt-5`: the zone name is decoration around the offset.
    let bare = lower
        .strip_prefix("utc")
        .or_else(|| lower.strip_prefix("gmt"))
        .map(str::trim)
        .unwrap_or(&lower);
    if bare.is_empty() {
        return Some(UtcOffset::UTC);
    }
    crate::config::parse_tz(bare)
}

fn parse_date(text: &str) -> Result<Date, String> {
    let bad = || format!("couldn't read {text:?} as a date (YYYY-MM-DD)");
    let mut parts = text.split('-');
    let (Some(y), Some(m), Some(d), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(bad());
    };
    let year: i32 = y.parse().map_err(|_| bad())?;
    let month: u8 = m.parse().map_err(|_| bad())?;
    let day: u8 = d.parse().map_err(|_| bad())?;
    let month = Month::try_from(month).map_err(|_| bad())?;
    Date::from_calendar_date(year, month, day).map_err(|_| bad())
}

/// `HH:MM`, or `HH:MM:SS` (which is how an edit writes back a stored start
/// that has seconds). Digits only: `u8::from_str` would take `+01:00` as one
/// o'clock, and a date followed by an offset is not a time.
fn parse_clock(text: &str) -> Result<Time, String> {
    let bad = || format!("couldn't read {text:?} as a time of day (HH:MM, 24h)");
    let parts: Vec<&str> = text.split(':').collect();
    let number = |part: &str| -> Result<u8, String> {
        if part.is_empty() || part.len() > 2 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad());
        }
        part.parse().map_err(|_| bad())
    };
    let (hour, minute, second) = match parts.as_slice() {
        [h, m] => (number(h)?, number(m)?, 0),
        [h, m, s] => (number(h)?, number(m)?, number(s)?),
        _ => return Err(bad()),
    };
    Time::from_hms(hour, minute, second).map_err(|_| bad())
}

/// Write `t` back into a compose field at `offset`, in the form
/// [`parse_event_time`] reads: `2026-12-24 19:00 +01:00`. The offset is always
/// spelled out, so an edit round-trips exactly whatever the editor's
/// configured zone is.
#[must_use]
pub fn format_event_input(t: OffsetDateTime, offset: UtcOffset) -> String {
    let local = t.checked_to_offset(offset);
    let (t, offset) = match local {
        Some(local) => (local, offset),
        None => (t, t.offset()),
    };
    // Seconds only when there are some, so a typed time reads back as typed
    // and a stored one with seconds is not changed by being shown.
    let seconds = if t.second() == 0 {
        String::new()
    } else {
        format!(":{:02}", t.second())
    };
    format!(
        "{:04}-{:02}-{:02} {}{seconds} {}",
        t.year(),
        u8::from(t.month()),
        t.day(),
        format_clock(t),
        signed_offset(offset)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::{datetime, offset};

    fn party() -> Event {
        Event {
            title: "Listening party".into(),
            location: Some("cIRC #music".into()),
            link: Some("https://example.com/party".into()),
            start_at: datetime!(2026-12-24 18:00 UTC),
            end_at: Some(datetime!(2026-12-24 21:00 UTC)),
            utc_offset_minutes: 60,
        }
    }

    #[test]
    fn offsets_read_the_way_people_write_them() {
        assert_eq!(format_offset(UtcOffset::UTC), "UTC");
        assert_eq!(format_offset(offset!(+1)), "UTC+01:00");
        assert_eq!(format_offset(offset!(-5:30)), "UTC-05:30");
    }

    #[test]
    fn a_span_is_shown_in_the_offset_asked_for() {
        let e = party();
        assert_eq!(format_span(&e, offset!(+1)), "Thu 24 Dec 2026, 19:00–22:00");
        assert_eq!(format_span(&e, offset!(-5)), "Thu 24 Dec 2026, 13:00–16:00");
        let mut late = party();
        late.end_at = Some(datetime!(2026-12-25 01:00 UTC));
        assert_eq!(
            format_span(&late, offset!(+1)),
            "Thu 24 Dec 2026, 19:00 – Fri 25 Dec, 02:00"
        );
        let mut open = party();
        open.end_at = None;
        assert_eq!(format_span(&open, offset!(+1)), "Thu 24 Dec 2026, 19:00");
    }

    #[test]
    fn the_countdown_tracks_the_event() {
        let e = party();
        assert_eq!(countdown(&e, datetime!(2026-12-20 18:00 UTC)), "in 4d");
        assert_eq!(countdown(&e, datetime!(2026-12-24 15:00 UTC)), "in 3h");
        assert_eq!(countdown(&e, datetime!(2026-12-24 17:30 UTC)), "in 30m");
        assert_eq!(
            countdown(&e, datetime!(2026-12-24 17:59:30 UTC)),
            "starting now"
        );
        assert_eq!(
            countdown(&e, datetime!(2026-12-24 19:00 UTC)),
            "happening now"
        );
        assert_eq!(countdown(&e, datetime!(2026-12-24 21:00 UTC)), "ended");
        let mut open = party();
        open.end_at = None;
        assert_eq!(countdown(&open, datetime!(2026-12-24 19:00 UTC)), "started");
    }

    #[test]
    fn a_list_shows_the_authors_time() {
        let s = list_summary(&party(), datetime!(2026-12-20 18:00 UTC), None);
        assert_eq!(s, "◆ Listening party · Thu 24 Dec 19:00 UTC+01:00 · in 4d");
    }

    fn text(lines: &[Line<'_>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn the_post_screen_shows_both_zones_only_when_they_differ() {
        let theme = Theme::default();
        let now = datetime!(2026-12-20 18:00 UTC);

        let same = text(&detail_lines(&party(), now, Some(offset!(+1)), &theme));
        assert!(same[1].contains("19:00–22:00 UTC+01:00"), "{same:?}");
        assert!(!same.iter().any(|l| l.contains("your time")), "{same:?}");
        assert!(same.iter().any(|l| l.contains("where  cIRC #music")));
        assert!(same
            .iter()
            .any(|l| l.contains("link   https://example.com/party")));

        let elsewhere = text(&detail_lines(&party(), now, Some(offset!(-5)), &theme));
        assert!(
            elsewhere
                .iter()
                .any(|l| l.contains("13:00–16:00") && l.contains("your time (UTC-05:00)")),
            "{elsewhere:?}"
        );

        // Unconfigured, UTC is said to be UTC, not "your time".
        let unknown = text(&detail_lines(&party(), now, None, &theme));
        assert!(
            unknown
                .iter()
                .any(|l| l.contains("18:00–21:00") && l.contains("in UTC")),
            "{unknown:?}"
        );
        assert!(!unknown.iter().any(|l| l.contains("your time")));
    }

    #[test]
    fn a_start_is_read_with_its_offset_or_the_configured_one() {
        let want = datetime!(2026-12-24 19:00 +01:00);
        for input in [
            "2026-12-24 19:00 +01:00",
            "2026-12-24 19:00 +0100",
            "2026-12-24 19:00 +1",
            "2026-12-24T19:00+01:00",
            "2026-12-24 19:00 UTC+1",
            "  2026-12-24   19:00   +01:00 ",
        ] {
            let t = parse_event_time(input, None).unwrap_or_else(|e| panic!("{input}: {e}"));
            assert_eq!(t, want, "{input}");
            assert_eq!(t.offset(), offset!(+1), "{input}: the offset is kept");
        }
        assert_eq!(
            parse_event_time("2026-12-24 18:00Z", None).unwrap(),
            datetime!(2026-12-24 18:00 UTC)
        );
        assert_eq!(
            parse_event_time("2026-12-24 13:00", Some(offset!(-5))).unwrap(),
            datetime!(2026-12-24 13:00 -05:00)
        );
    }

    #[test]
    fn a_start_without_any_offset_is_refused_rather_than_guessed() {
        let err = parse_event_time("2026-12-24 19:00", None).unwrap_err();
        assert!(err.contains("offset"), "{err}");
    }

    #[test]
    fn nonsense_is_refused_with_a_reason() {
        for input in [
            "tomorrow",
            "2026-13-01 10:00 +0",
            "2026-02-30 10:00 +0",
            "2026-12-24 25:00 +0",
            "2026-12-24 19:60 +0",
            "2026-12-24 19:00 +25",
            "2026-12-24 19:00 +01:00 extra",
            "19:00 +01:00",
            "",
        ] {
            assert!(
                parse_event_time(input, Some(UtcOffset::UTC)).is_err(),
                "{input}"
            );
        }
    }

    #[test]
    fn a_bare_end_time_is_on_the_start_day_or_the_next() {
        let start = datetime!(2026-12-24 19:00 +01:00);
        assert_eq!(
            parse_event_end("22:00", start).unwrap(),
            datetime!(2026-12-24 22:00 +01:00)
        );
        assert_eq!(
            parse_event_end("01:00", start).unwrap(),
            datetime!(2026-12-25 01:00 +01:00),
            "past midnight rolls to the next day"
        );
        assert_eq!(
            parse_event_end("2026-12-26 12:00", start).unwrap(),
            datetime!(2026-12-26 12:00 +01:00),
            "a dated end takes the start's offset"
        );
        assert_eq!(
            parse_event_end("2026-12-26 12:00 Z", start).unwrap(),
            datetime!(2026-12-26 12:00 UTC)
        );
    }

    #[test]
    fn the_end_of_time_draws_rather_than_panicking() {
        // Anyone can post an event at the last representable minute, and an
        // offset east of it would carry the local time past year 9999.
        let edge = Event {
            title: "Last call".into(),
            location: None,
            link: None,
            start_at: datetime!(9999-12-31 23:59 UTC),
            end_at: Some(datetime!(9999-12-31 23:59:30 UTC)),
            utc_offset_minutes: 840,
        };
        let now = datetime!(2026-12-20 18:00 UTC);
        let _ = list_summary(&edge, now, Some(offset!(+14)));
        let _ = format_span(&edge, offset!(+14));
        let _ = detail_lines(&edge, now, Some(offset!(+14)), &Theme::default());
        let _ = format_event_input(edge.start_at, offset!(+14));
        assert!(parse_event_end("01:00", datetime!(9999-12-31 23:00 -05:00)).is_err());
    }

    #[test]
    fn a_sign_is_not_a_time_of_day() {
        assert!(parse_event_time("2026-12-24 +01:00", Some(UtcOffset::UTC)).is_err());
        assert!(parse_event_end("+02:00", datetime!(2026-12-24 19:00 UTC)).is_err());
        assert!(parse_event_time("2026-12-24 +5:00", None).is_err());
    }

    #[test]
    fn seconds_survive_the_prefill() {
        let t = datetime!(2026-12-24 19:00:30 +01:00);
        let text = format_event_input(t, offset!(+1));
        assert_eq!(parse_event_time(&text, None).unwrap(), t, "{text}");
    }

    #[test]
    fn a_list_adds_the_readers_time_when_it_differs() {
        let now = datetime!(2026-12-20 18:00 UTC);
        let s = list_summary(&party(), now, Some(offset!(-5)));
        assert!(s.contains("19:00 UTC+01:00 (13:00 yours)"), "{s}");
        let same = list_summary(&party(), now, Some(offset!(+1)));
        assert!(!same.contains("yours"), "{same}");
    }

    #[test]
    fn what_an_edit_prefills_reads_back_exactly() {
        let e = party();
        let start = format_event_input(e.start_at, e.author_offset());
        assert_eq!(start, "2026-12-24 19:00 +01:00");
        assert_eq!(parse_event_time(&start, None).unwrap(), e.start_at);
        let west = format_event_input(e.start_at, offset!(-5:30));
        assert_eq!(west, "2026-12-24 12:30 -05:30");
        assert_eq!(parse_event_time(&west, None).unwrap(), e.start_at);
    }
}
