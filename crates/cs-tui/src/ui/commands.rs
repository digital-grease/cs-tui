//! Which slash commands the server will recognize (API v0.9.8, § Commands).
//!
//! Both cIRC and C-Mail expand slash commands server-side, and anything that
//! is not a command is posted as plain text. That is the problem this module
//! exists for: a typo'd `/dcie 2d6` is not an error to the server, it is a
//! message reading "/dcie 2d6" posted to the room for everyone to see. Checking
//! the name here lets the client refuse to send it instead.
//!
//! **Names only.** Whether `/dice 4d6kh3` parses is the server's business, and
//! a recognized command with bad syntax still round-trips for its
//! `400 VALIDATION_ERROR`. This only answers "is this word a command at all".
//!
//! Three details from § Commands that are easy to get wrong:
//!
//! - **`/img` is known**, even though it is website-only. The spec says to send
//!   it and it "posts as plain text", so rejecting it locally would block
//!   documented behavior. It is in [`BASE`] for that reason, not by accident.
//! - **`/dice` takes colons in the command word itself** (`/dice:6`,
//!   `/dice:4:20`), so the word is matched up to its first colon rather than
//!   whole.
//! - **Styles chain with `+`** (`/comic+rainbow`), and every style combines
//!   except `/spoiler`, which is rejected in a chain even though each name in
//!   it is individually valid.
//!
//! Only a *command-shaped* word is checked: letters and digits, with the `:`
//! and `+` the forms above use. Plain text that merely starts with `/` (a path
//! like `/usr/bin`, a subreddit like `/r/rust`, `/shrug ¯\_(ツ)_/¯` aside) can
//! be no command's name, and "plain text is posted as-is", so it sends.
use std::collections::HashSet;

/// Which surface is being posted to.
///
/// § Commands marks the `/mute` family and `/localtime` cIRC-only; sending one
/// in a C-Mail conversation is a `400`, so the client should not offer it
/// there. `/art` was cIRC-only too until v0.9.8, which opened it to C-Mail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    /// A cIRC room.
    Circ,
    /// A C-Mail conversation.
    Cmail,
}

/// Commands both surfaces accept. v0.9.8 added `/coin`, `/spin` and
/// `/tarot`, and opened `/art` to C-Mail.
const BASE: [&str; 16] = [
    "me", "poke", "hug", "hi5", "slap", "dice", "coin", "spin", "8ball", "fortune", "tarot", "gif",
    "song", "art", "help",
    // Website-only, but documented as posting as plain text rather than
    // failing, so it is never rejected here. See the module doc.
    "img",
];

/// Commands only a cIRC room accepts. `/localtime` arrived in v0.9.0.
const CIRC_ONLY: [&str; 5] = ["mute", "unmute", "muted", "unmuteall", "localtime"];

/// The twelve text styles, each usable alone or chained with `+`.
const STYLES: [&str; 12] = [
    "blink", "l33t", "comic", "cursive", "times", "rainbow", "flip", "quiet", "slow", "glitch",
    "spoiler", "wave",
];

/// The one style that may not appear in a chain.
const UNCHAINABLE: &str = "spoiler";

/// Whether `draft` starts with something the server would read as a command.
///
/// A draft that does not begin with `/` is ordinary text and always sends.
#[must_use]
pub fn looks_like_command(draft: &str) -> bool {
    draft.trim_start().starts_with('/')
}

/// The command word of `draft`, `/` included, as the user typed it.
///
/// For the error message, so it echoes back what they actually wrote rather
/// than a normalized form.
#[must_use]
pub fn command_word(draft: &str) -> &str {
    draft.split_whitespace().next().unwrap_or_default()
}

/// Whether the server would recognize the command starting `draft`.
///
/// Returns `true` for a draft that is not a command at all, so the caller can
/// use this as a plain "may I send this" gate.
///
/// ```ignore
/// if !commands::is_known(&draft, Surface::Circ) {
///     // refuse locally rather than posting the typo to the room
/// }
/// ```
#[must_use]
pub fn is_known(draft: &str, surface: Surface) -> bool {
    if !looks_like_command(draft) {
        return true;
    }
    let word = command_word(draft);
    let Some(rest) = word.strip_prefix('/') else {
        return true;
    };
    // Not shaped like a command name at all: plain text, which the server
    // posts as written, so there is no typo here to catch.
    if !rest.is_empty()
        && !rest
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == ':' || c == '+')
    {
        return true;
    }
    // `/dice:4:20` carries its arguments in the command word; match the name.
    let name = rest.split(':').next().unwrap_or_default().to_lowercase();
    if name.is_empty() {
        return false;
    }
    if name.contains('+') {
        return is_style_chain(&name);
    }
    if STYLES.contains(&name.as_str()) || BASE.contains(&name.as_str()) {
        return true;
    }
    surface == Surface::Circ && CIRC_ONLY.contains(&name.as_str())
}

/// Fill in a bare `/localtime` (v0.9.0 § Commands).
///
/// The command posts "It's HH:MM o'clock where @you is", and the spec is plain
/// that the time has to come from the client: "Pass your local time, 24h; the
/// server can't see your clock." So `/localtime` on its own is completed here
/// to `/localtime HH:MM` from `clock`, the reader's local hour and minute.
///
/// `clock` is `None` when this client does not know the reader's time, which
/// is the case until they set `timezone` in config.toml: guessing UTC would
/// announce the wrong time to the whole room, so a bare command is refused
/// with the message to show instead. A `/localtime` that already carries an
/// argument, and anything that is not `/localtime` at all, passes through
/// untouched; checking the `HH:MM` is the server's job.
pub fn complete_localtime(draft: &str, clock: Option<(u8, u8)>) -> Result<String, &'static str> {
    let trimmed = draft.trim();
    if !trimmed.eq_ignore_ascii_case("/localtime") {
        return Ok(draft.to_string());
    }
    match clock {
        Some((hour, minute)) => Ok(format!("/localtime {hour:02}:{minute:02}")),
        None => Err("/localtime needs your time: /localtime HH:MM, or set timezone in config.toml"),
    }
}

/// Restate a `/localtime HH:MM` with the time it is now, for a retry.
///
/// The command means "it is this time where I am", so a send that failed and
/// is retried twenty minutes later must not announce the old time. Only the
/// exact shape [`complete_localtime`] produces is touched, and only when the
/// clock is known; anything else is resent as it was.
#[must_use]
pub fn refresh_localtime(content: &str, clock: Option<(u8, u8)>) -> String {
    let is_filled = content.strip_prefix("/localtime ").is_some_and(|t| {
        let b = t.as_bytes();
        b.len() == 5 && b[2] == b':' && [b[0], b[1], b[3], b[4]].iter().all(u8::is_ascii_digit)
    });
    match clock {
        Some((hour, minute)) if is_filled => format!("/localtime {hour:02}:{minute:02}"),
        _ => content.to_string(),
    }
}

/// Whether `draft` is a text-styled message: its command word is one of the
/// styles, or a chain of them (`/comic+rainbow`).
///
/// Matters for line breaks in a cIRC room: since v0.9.1 "line breaks in a
/// styled message's text become spaces" (§ Send a Message, cIRC), so a styled
/// draft posts there as one line however many it was typed on. C-Mail's
/// section says nothing of the kind. Only the names are checked, as
/// [`is_known`] does; whether the chain is a legal one is its business.
///
/// ```ignore
/// assert!(commands::is_styled("/rainbow hello"));
/// assert!(!commands::is_styled("/me waves"));
/// ```
#[must_use]
pub fn is_styled(draft: &str) -> bool {
    if !looks_like_command(draft) {
        return false;
    }
    let Some(name) = command_word(draft).strip_prefix('/') else {
        return false;
    };
    let name = name.to_lowercase();
    !name.is_empty() && name.split('+').all(|part| STYLES.contains(&part))
}

/// Whether a `+`-joined name is a legal style chain.
///
/// Every part has to be a style, and `spoiler` may not be one of them unless it
/// is the only one, which § Commands states as "every style combines except
/// `/spoiler`". Duplicates are rejected too: `/rainbow+rainbow` is not
/// something the website can produce, so it is far more likely a typo than
/// intent.
fn is_style_chain(name: &str) -> bool {
    let parts: Vec<&str> = name.split('+').collect();
    if parts.len() < 2 {
        return false;
    }
    if !parts.iter().all(|p| STYLES.contains(p)) {
        return false;
    }
    if parts.contains(&UNCHAINABLE) {
        return false;
    }
    let unique: HashSet<&&str> = parts.iter().collect();
    unique.len() == parts.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_is_never_treated_as_a_command() {
        for draft in ["hello", "  hello", "50/50 odds", ""] {
            assert!(!looks_like_command(draft), "{draft:?}");
            assert!(is_known(draft, Surface::Circ), "{draft:?}");
        }
    }

    #[test]
    fn every_command_in_the_spec_table_is_recognized() {
        for name in [
            "/me", "/poke", "/hug", "/hi5", "/slap", "/dice", "/8ball", "/fortune", "/gif",
            "/song", "/help",
        ] {
            assert!(
                is_known(&format!("{name} some args"), Surface::Circ),
                "{name} is in the spec's command table"
            );
            assert!(is_known(name, Surface::Cmail), "{name} works in C-Mail too");
        }
    }

    #[test]
    fn a_styled_draft_is_told_apart_from_other_commands_and_text() {
        for style in STYLES {
            assert!(is_styled(&format!("/{style} hi")), "/{style}");
        }
        assert!(is_styled("/comic+rainbow two\nlines"));
        assert!(
            is_styled("/RAINBOW shouting"),
            "names match case-insensitively"
        );
        for draft in [
            "/me waves",
            "/art\n /\\",
            "/rainbowz hi",
            "rainbow",
            "/",
            "",
        ] {
            assert!(!is_styled(draft), "{draft:?}");
        }
        assert!(
            !is_styled("/rainbow+me hi"),
            "every link in a chain is a style"
        );
    }

    #[test]
    fn every_style_in_the_spec_table_is_recognized_alone() {
        for style in STYLES {
            assert!(
                is_known(&format!("/{style} hello"), Surface::Circ),
                "/{style} is a style the server accepts"
            );
        }
    }

    #[test]
    fn a_typo_is_refused_on_both_surfaces() {
        for draft in ["/dcie 2d6", "/halp", "/rainbo hi", "/"] {
            assert!(!is_known(draft, Surface::Circ), "{draft:?}");
            assert!(!is_known(draft, Surface::Cmail), "{draft:?}");
        }
    }

    #[test]
    fn text_that_only_starts_with_a_slash_is_plain_text() {
        // § Commands: "Plain text is posted as-is." No command's name has a
        // second `/`, a dot or a bracket in it, so these are not typos.
        for draft in [
            "/r/rust is great",
            "/usr/bin/env",
            "/etc/hosts",
            "/o\\ hi",
            "/:)",
        ] {
            assert!(is_known(draft, Surface::Circ), "{draft:?}");
            assert!(is_known(draft, Surface::Cmail), "{draft:?}");
        }
    }

    #[test]
    fn the_v098_commands_work_on_both_surfaces() {
        // v0.9.8 § Commands: `/coin`, `/spin` and `/tarot` are new, `/8ball`'s
        // question became optional, and `/art` is no longer cIRC-only.
        for draft in [
            "/coin",
            "/spin",
            "/tarot",
            "/tarot will it ship?",
            "/8ball",
            "/art\n /\\_/\\",
        ] {
            assert!(is_known(draft, Surface::Circ), "{draft:?}");
            assert!(is_known(draft, Surface::Cmail), "{draft:?}");
        }
    }

    #[test]
    fn the_circ_only_family_is_refused_in_cmail() {
        for name in ["/mute someone", "/unmute someone", "/muted", "/unmuteall"] {
            assert!(is_known(name, Surface::Circ), "{name} is a cIRC command");
            assert!(
                !is_known(name, Surface::Cmail),
                "{name} is cIRC-only per the spec, and is a 400 in C-Mail"
            );
        }
    }

    #[test]
    fn localtime_is_a_circ_only_command() {
        assert!(is_known("/localtime 21:30", Surface::Circ));
        assert!(is_known("/localtime", Surface::Circ));
        assert!(!is_known("/localtime 21:30", Surface::Cmail));
    }

    #[test]
    fn a_bare_localtime_is_filled_from_the_readers_clock() {
        assert_eq!(
            complete_localtime("/localtime", Some((9, 5))).as_deref(),
            Ok("/localtime 09:05")
        );
        assert_eq!(
            complete_localtime("  /LocalTime  ", Some((21, 30))).as_deref(),
            Ok("/localtime 21:30")
        );
    }

    #[test]
    fn a_bare_localtime_without_a_known_clock_is_refused() {
        assert!(complete_localtime("/localtime", None).is_err());
    }

    #[test]
    fn localtime_with_an_argument_and_other_drafts_pass_through() {
        for draft in ["/localtime 07:45", "hello", "/me waves", "/localtimes"] {
            assert_eq!(complete_localtime(draft, None).as_deref(), Ok(draft));
        }
    }

    #[test]
    fn a_retried_localtime_states_the_time_it_is_now() {
        assert_eq!(
            refresh_localtime("/localtime 21:30", Some((21, 50))),
            "/localtime 21:50"
        );
        // Without a clock there is nothing better to send.
        assert_eq!(
            refresh_localtime("/localtime 21:30", None),
            "/localtime 21:30"
        );
        for other in ["/localtime", "/localtime 9:30", "/localtime soon", "hello"] {
            assert_eq!(refresh_localtime(other, Some((1, 2))), other);
        }
    }

    #[test]
    fn img_is_known_because_the_spec_says_it_posts_as_plain_text() {
        // Rejecting this would block behavior the spec documents. It is
        // website-only, not invalid.
        assert!(is_known("/img https://example.com/a.png", Surface::Circ));
        assert!(is_known("/img https://example.com/a.png", Surface::Cmail));
    }

    #[test]
    fn dice_carries_its_arguments_in_the_command_word() {
        for draft in [
            "/dice",
            "/dice:6",
            "/dice:4:20",
            "/dice 4d6kh3",
            "/dice:6 extra",
        ] {
            assert!(
                is_known(draft, Surface::Circ),
                "{draft:?} is a documented /dice form"
            );
        }
    }

    #[test]
    fn styles_chain_with_plus() {
        assert!(is_known("/comic+rainbow hello", Surface::Circ));
        assert!(is_known("/blink+l33t+wave hi", Surface::Circ));
        assert!(
            !is_known("/comic+nonsense hi", Surface::Circ),
            "a chain is only as good as its worst part"
        );
    }

    #[test]
    fn spoiler_is_the_one_style_that_cannot_chain() {
        assert!(
            is_known("/spoiler hidden", Surface::Circ),
            "alone it is fine"
        );
        for draft in ["/spoiler+rainbow hi", "/rainbow+spoiler hi"] {
            assert!(
                !is_known(draft, Surface::Circ),
                "{draft:?}: the spec says every style combines except /spoiler"
            );
        }
    }

    #[test]
    fn a_repeated_style_in_a_chain_reads_as_a_typo() {
        assert!(!is_known("/rainbow+rainbow hi", Surface::Circ));
    }

    #[test]
    fn matching_is_case_insensitive() {
        assert!(is_known("/DICE:6", Surface::Circ));
        assert!(is_known("/Comic+RAINBOW hi", Surface::Circ));
    }

    #[test]
    fn the_error_echoes_back_what_was_typed() {
        assert_eq!(command_word("/dcie 2d6"), "/dcie");
        assert_eq!(command_word("  /Halp now"), "/Halp");
    }

    #[test]
    fn article_is_not_the_art_command() {
        // `/art` is a prefix of `/article`, and only whole-word matching keeps
        // a message that happens to start with a longer word from being read
        // as the command.
        assert!(!is_known("/article about rust", Surface::Circ));
    }
}
