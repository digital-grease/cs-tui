//! Decoding the `/art` payload carried by a chat message (API v0.9.8).
//!
//! Art is posted with `/art` (§ Commands) and comes back as a message whose
//! `style` is `"art"` and whose `content` is base64-encoded rather than readable
//! text (§ Message fields). The canvas the server enforces is 80 columns by 25
//! lines, and the spec is explicit that leading spaces are preserved "because
//! they're the picture", so nothing in this module trims, reflows or otherwise
//! tidies a line.
//!
//! The spec leaves three things open. What this module does about each:
//!
//! - **Which base64 alphabet.** § Message fields says only "base64-encoded". A
//!   browser `btoa()`, which is what the website posts with, emits standard
//!   base64 *with* padding, so that engine is tried first. The padless and
//!   URL-safe variants follow, and the first engine that yields something
//!   text-shaped wins. (The URL-safe padless engine used elsewhere in this
//!   workspace is for JWTs, a different problem, and is deliberately not the
//!   first guess here.)
//! - **Whether the decoded bytes are UTF-8.** They are not guaranteed to be, so
//!   the conversion is lossy: an undecodable byte becomes U+FFFD rather than
//!   costing the reader the whole picture. The known limitation is CP437 art,
//!   the DOS box-drawing set, whose high bytes are not UTF-8 and so arrive as
//!   replacement characters. Rendering that faithfully needs a codepage table,
//!   which stays out of scope until a real message proves it is needed.
//! - **What to do when nothing decodes.** Show the raw `content`. A message
//!   rendered oddly is strictly better than a message that vanishes.
//!
//! Wrapping and styling are not done here: [`super::chat`] hard-wraps the
//! decoded lines to the pane so that runs of spaces survive, which the
//! word-wrapping path would collapse.
use base64::engine::general_purpose;
use base64::Engine as _;

/// At most this share of the decoded bytes may be control bytes for the decode
/// to be believed, as a reciprocal (5 means one fifth, so 20%).
///
/// Real art is printable text plus newlines. A run of control bytes means some
/// engine happily decoded something that was never base64 in the first place,
/// and the raw content is the better answer.
const CONTROL_BYTE_LIMIT: usize = 5;

/// Widest row an `/art` picture may have (§ Commands: "max 80 columns × 25
/// lines"; "going over returns a `400` telling you which limit you hit").
pub const CANVAS_COLS: usize = 80;

/// Most rows an `/art` picture may have. See [`CANVAS_COLS`].
pub const CANVAS_ROWS: usize = 25;

/// Decode the `content` of a `style: "art"` message into displayable text.
///
/// Line breaks are preserved as `\n` and every leading space survives, so the
/// result is ready to hand to [`super::chat::hard_wrap`]. Falls back to
/// `content` itself, newline-normalized, when no base64 engine produces
/// text-shaped bytes. Never panics, and never returns nothing for a non-empty
/// input.
///
/// ```ignore
/// let picture = art::decode_art(&message.content);
/// ```
#[must_use]
pub fn decode_art(content: &str) -> String {
    decode_base64(content).unwrap_or_else(|| normalize(content))
}

/// Try every base64 alphabet in turn, returning the first decode that looks
/// like text. ASCII whitespace is stripped first, so art that arrives wrapped
/// across several base64 lines still decodes.
fn decode_base64(content: &str) -> Option<String> {
    let compact: String = content.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.is_empty() {
        return None;
    }
    // Standard-with-padding first: that is what a browser `btoa()` emits.
    for engine in [
        general_purpose::STANDARD,
        general_purpose::STANDARD_NO_PAD,
        general_purpose::URL_SAFE,
        general_purpose::URL_SAFE_NO_PAD,
    ] {
        let Ok(bytes) = engine.decode(&compact) else {
            continue;
        };
        if !looks_like_text(&bytes) {
            continue;
        }
        return Some(normalize(&String::from_utf8_lossy(&bytes)));
    }
    None
}

/// Whether `bytes` are plausibly the text of a picture rather than the result
/// of reading something that was never base64.
fn looks_like_text(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    let control = bytes
        .iter()
        .filter(|b| b.is_ascii_control() && !matches!(b, b'\n' | b'\r' | b'\t'))
        .count();
    control * CONTROL_BYTE_LIMIT <= bytes.len()
}

/// Normalize line endings and drop one trailing newline.
///
/// A bare `\r` would be filtered out by ratatui's own control-character
/// stripping and silently join two rows of the picture, so carriage returns
/// become line breaks instead. Exactly one trailing newline is dropped, since a
/// picture stored with a final newline would otherwise render a phantom blank
/// row under itself; any further blank lines are kept, because they may be part
/// of the composition.
fn normalize(text: &str) -> String {
    let mut unified = text.replace("\r\n", "\n").replace('\r', "\n");
    if unified.ends_with('\n') {
        unified.pop();
    }
    unified
}

// ---- composing art (§ Commands: `/art`, cIRC and, since v0.9.8, C-Mail) ----

/// The body to send for a composed draft.
///
/// An ordinary message is trimmed, as it always was, which takes blank lines off
/// both ends but leaves the line breaks inside it alone: since v0.9.1 those are
/// part of the message (§ Send a Message). An `/art` draft is not trimmed:
/// § Commands says the picture goes on the lines after the command and is
/// "stored as-is, leading spaces are preserved, because they're the picture", so
/// trimming would eat the indentation of the first row and any trailing row that
/// ends in spaces. Only trailing newlines are removed, since those are an
/// artefact of composing (the full editor always leaves one) rather than part
/// of the picture.
pub fn send_content(draft: &str) -> String {
    if is_art_draft(draft) {
        return draft.trim_end_matches(['\n', '\r']).to_string();
    }
    draft.trim().to_string()
}

/// What to tell the reader instead of sending an `/art` draft that does not fit
/// the canvas, [`CANVAS_COLS`] by [`CANVAS_ROWS`]
/// (§ Commands).
///
/// The server refuses such a picture with a `400` naming the limit, and left to
/// it the refusal lands in the outgoing strip as a failed send that `Ctrl+R`
/// can only fail again. Caught here, the draft stays in the composer and the
/// warning names the limit the way the server would.
///
/// The picture is the lines after the command, which is where § Commands says
/// it goes. Anything typed after `/art` on the command's own line is counted as
/// a row too, since the spec does not say the server ignores it. Columns are
/// counted in UTF-16 units, the cautious reading of a JavaScript server's
/// `.length`, as the message length is (see [`cs_api::message_len`]).
///
/// `content` must be an art draft (see [`is_art_draft`]) as it will be sent.
pub fn art_canvas_notice(content: &str) -> Option<String> {
    let rest = content.get("/art".len()..)?;
    let (command_line, below) = match rest.split_once('\n') {
        Some((line, below)) => (line, Some(below)),
        None => (rest, None),
    };
    let mut rows: Vec<&str> = Vec::new();
    // Past the one separator that ends the command word.
    let inline = command_line
        .strip_prefix(char::is_whitespace)
        .unwrap_or(command_line);
    if !inline.trim().is_empty() {
        rows.push(inline);
    }
    if let Some(below) = below {
        rows.extend(below.split('\n'));
    }
    let (max_rows, max_cols) = (CANVAS_ROWS, CANVAS_COLS);
    if rows.len() > max_rows {
        return Some(format!("art too tall: {} of {max_rows} rows", rows.len()));
    }
    rows.iter().enumerate().find_map(|(i, row)| {
        let cols = cs_api::message_len(row);
        (cols > max_cols).then(|| {
            format!(
                "art too wide: row {} is {cols} of {max_cols} columns",
                i + 1
            )
        })
    })
}

/// Whether a draft is an `/art` post: the command has to start the content, and
/// has to be the whole first word, so `/article` is ordinary text.
///
/// Case-insensitive, as [`super::commands::is_known`] is: it accepts `/ART` as
/// a command, so treating it as text here would trim the picture's indentation
/// and then refuse it as too many lines.
pub fn is_art_draft(draft: &str) -> bool {
    const ART: &str = "/art";
    // `get` rather than slicing, so a multibyte character in the first four
    // bytes is a mismatch rather than a panic.
    let Some(head) = draft.get(..ART.len()) else {
        return false;
    };
    let rest = &draft[ART.len()..];
    head.eq_ignore_ascii_case(ART) && (rest.is_empty() || rest.starts_with(char::is_whitespace))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cat from § Commands' own `/art` example.
    const CAT: &str = " /\\_/\\\n( o.o )\n > ^ <";

    fn encode_standard(text: &str) -> String {
        general_purpose::STANDARD.encode(text)
    }

    /// The decoded picture split into rows, the way the chat renderer sees it.
    fn rows_of(content: &str) -> Vec<String> {
        decode_art(content)
            .split('\n')
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn standard_padded_base64_is_decoded() {
        // A browser `btoa()` emits standard base64 with padding, so that is the
        // engine tried first.
        assert_eq!(decode_art(&encode_standard(CAT)), CAT);

        // A payload whose length forces `=` padding, which the padless engines
        // would refuse outright.
        let padded = encode_standard("ab");
        assert!(padded.ends_with('='), "the fixture should carry padding");
        assert_eq!(decode_art(&padded), "ab");
    }

    #[test]
    fn padless_and_url_safe_alphabets_also_decode() {
        // A payload whose encoding actually differs between the two alphabets,
        // so the URL-safe cases are genuinely exercised rather than decoding a
        // string that happens to be alphabet-neutral.
        let payload = "ab~ab?";
        assert_ne!(
            general_purpose::STANDARD.encode(payload),
            general_purpose::URL_SAFE.encode(payload),
            "the fixture must use the alphabet-specific characters",
        );
        for encoded in [
            general_purpose::STANDARD.encode(payload),
            general_purpose::STANDARD_NO_PAD.encode(payload),
            general_purpose::URL_SAFE.encode(payload),
            general_purpose::URL_SAFE_NO_PAD.encode(payload),
        ] {
            assert_eq!(decode_art(&encoded), payload, "failed on {encoded}");
        }
    }

    #[test]
    fn leading_spaces_are_preserved_exactly() {
        // § Commands: leading spaces are the picture, so they must survive the
        // round trip untouched, including a run of them.
        let picture = "    /\\\n   /  \\\n  /____\\";
        assert_eq!(
            rows_of(&encode_standard(picture)),
            vec!["    /\\", "   /  \\", "  /____\\"],
        );
    }

    #[test]
    fn interior_blank_lines_survive() {
        let picture = "top\n\n\nbottom";
        assert_eq!(rows_of(&encode_standard(picture)).len(), 4);
    }

    #[test]
    fn a_single_trailing_newline_is_dropped_but_not_two() {
        assert_eq!(rows_of(&encode_standard("hi\n")), vec!["hi"]);
        assert_eq!(rows_of(&encode_standard("hi\n\n")), vec!["hi", ""]);
    }

    #[test]
    fn carriage_returns_become_line_breaks() {
        assert_eq!(rows_of(&encode_standard("a\r\nb\rc")), vec!["a", "b", "c"]);
    }

    #[test]
    fn base64_split_across_lines_still_decodes() {
        // Whitespace inside the payload is stripped before decoding, so art that
        // arrives wrapped is not lost.
        let encoded = encode_standard(CAT);
        let wrapped = format!("{}\n{}", &encoded[..8], &encoded[8..]);
        assert_eq!(decode_art(&wrapped), CAT);
    }

    #[test]
    fn undecodable_content_falls_back_to_the_raw_text() {
        // Losing the message would be worse than showing it oddly.
        assert_eq!(decode_art(CAT), CAT, "the raw picture is shown as-is");
        assert_eq!(decode_art("not base64!!"), "not base64!!");
    }

    #[test]
    fn a_decode_full_of_control_bytes_is_rejected() {
        // Some inputs decode under one alphabet or another into binary noise.
        // That is a false positive, so the raw content wins instead.
        let noise: Vec<u8> = (0u8..32).collect();
        let encoded = general_purpose::STANDARD.encode(noise);
        assert_eq!(decode_art(&encoded), encoded);
    }

    #[test]
    fn non_utf8_bytes_degrade_to_replacement_characters() {
        // The documented CP437 limitation: high bytes are not UTF-8, so they
        // arrive as U+FFFD instead of panicking or dropping the picture.
        let encoded = general_purpose::STANDARD.encode([b'a', 0xc9, 0xcd, b'b']);
        let decoded = decode_art(&encoded);
        assert!(decoded.starts_with('a'), "{decoded:?}");
        assert!(decoded.ends_with('b'), "{decoded:?}");
        assert!(decoded.contains('\u{fffd}'), "{decoded:?}");
    }

    #[test]
    fn empty_content_yields_one_empty_line() {
        assert_eq!(decode_art(""), "");
        assert_eq!(rows_of(""), vec![String::new()]);
        assert_eq!(rows_of("   "), vec!["   "], "whitespace-only is kept");
    }

    #[test]
    fn a_full_canvas_decodes_row_for_row() {
        // § Commands puts the canvas at 80 columns by 25 lines. Nothing here
        // clamps to it, but a picture that fills it must come back intact.
        let picture: String = (0..25)
            .map(|row| format!("{}{row}", " ".repeat(78)))
            .collect::<Vec<_>>()
            .join("\n");
        let decoded = rows_of(&encode_standard(&picture));
        assert_eq!(decoded.len(), 25);
        assert!(decoded[7].starts_with("       "), "{:?}", decoded[7]);
        assert!(decoded[7].ends_with('7'));
    }
}
