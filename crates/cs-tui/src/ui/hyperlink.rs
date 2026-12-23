//! OSC 8 terminal hyperlinks for ratatui buffers.
//!
//! ratatui draws a grid of single-grapheme cells, and its text paths
//! (`Buffer::set_stringn`, `Span::styled_graphemes`) strip every grapheme that
//! contains a control character — so an OSC 8 escape sequence can't ride inside a
//! `Span`. The supported way to emit raw escapes is to write the whole sequence
//! into one cell's `symbol` (which the crossterm backend prints verbatim) and
//! mark the cells it visually covers as "skip" so the frame diff leaves them
//! alone. This is the same trick `ratatui-image` uses to overlay graphics; here
//! the cell carries a hyperlink instead.
//!
//! The entire `OSC 8 open · visible text · OSC 8 close` triple lives in a SINGLE
//! cell, which keeps it atomic: whenever the diff redraws that cell it emits the
//! complete, self-contained link, and when it doesn't, nothing leaks. Splitting
//! the open and close across two cells would let the active-link state bleed onto
//! whatever unrelated cells the diff happens to redraw between them.
//!
//! Where each link sits comes from the wrapper ([`super::cells::Wrapped`]), which
//! records it while it lays the text out. [`linkify_run`] then checks that the
//! screen shows exactly that text before linking it, so a link can never land on
//! anything but the URL it opens.

use ratatui::buffer::{Buffer, CellDiffOption};
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::Frame;
use std::num::NonZeroU16;

use super::cells::{self, LinkRun, Wrapped};

/// ESC, the lead byte of every escape/OSC sequence.
const ESC: char = '\u{1b}';

/// Strip control characters (C0 + DEL) from `s`.
///
/// Writing into a cell's `symbol` bypasses ratatui's own control-char filtering
/// (which normally protects against escape-sequence injection from posted
/// content). Since a link `url` is attacker-controlled, an embedded `ESC`/`BEL`
/// could terminate the OSC 8 sequence early and inject arbitrary terminal
/// escapes. Dropping every control char closes that hole: with no `ESC` left, no
/// further escape or OSC sequence can be formed. Real URLs contain no control
/// characters, so well-formed links are unaffected.
fn strip_controls(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

/// Wrap `text` in an OSC 8 hyperlink to `url`:
/// `ESC ] 8 ; ; url ST   text   ESC ] 8 ; ; ST`, where the string terminator
/// `ST` is `ESC \`. Terminals that don't understand OSC 8 swallow the two OSC
/// sequences and print just `text`, so this degrades to plain text.
///
/// Both `url` and `text` are stripped of control characters first — see
/// [`strip_controls`] — so neither can break out of the sequence.
pub fn osc8(url: &str, text: &str) -> String {
    let url = strip_controls(url);
    let text = strip_controls(text);
    format!("{ESC}]8;;{url}{ESC}\\{text}{ESC}]8;;{ESC}\\")
}

/// Put `symbol`, an escape sequence that prints `cells` columns, into the cell at
/// (`x`, `y`), and keep the diff off the cells it covers.
///
/// The width is stated outright. ratatui otherwise measures the symbol, escape
/// bytes, address and all, takes it for a glyph a hundred columns wide, and
/// leaves that many of the following cells undrawn: whatever the frame put to
/// the right of a link, or on the rows below it, never reached the terminal.
pub(super) fn place_sequence(buf: &mut Buffer, x: u16, y: u16, cells: u16, symbol: &str) {
    let Some(cell) = buf.cell_mut((x, y)) else {
        return;
    };
    cell.set_symbol(symbol);
    cell.set_diff_option(CellDiffOption::ForcedWidth(NonZeroU16::MIN));
    for x in x.saturating_add(1)..x.saturating_add(cells) {
        if let Some(cell) = buf.cell_mut((x, y)) {
            cell.set_diff_option(CellDiffOption::Skip);
        }
    }
}

/// What the screen shows in `cells` columns from (`x`, `y`) on. A wide glyph
/// lives in its first cell and leaves the next one blank, so that one is passed
/// over.
pub(super) fn text_at(buf: &Buffer, x: u16, y: u16, cells: u16) -> String {
    let end = x.saturating_add(cells);
    let mut out = String::new();
    let mut at = x;
    while at < end {
        let Some(cell) = buf.cell((at, y)) else { break };
        out.push_str(cell.symbol());
        at = at.saturating_add((cells::width(cell.symbol()) as u16).max(1));
    }
    out
}

/// Turn one link's run of already-painted cells into an OSC 8 hyperlink.
///
/// `at` is the (column, row) inside `area` where the run starts. The first
/// cell's symbol is replaced with the atomic OSC 8 sequence, and the rest of the
/// run is flagged `skip` so the diff keeps the glyphs the terminal printed from
/// that sequence. Cell styling (colour/underline) is left untouched. Returns
/// whether the link was made.
///
/// Guard: the screen has to show exactly the run's text there. A prefix is not
/// enough: `https://bank.com` is a prefix of `https://bank.com.evil.example`,
/// and a post could line the two up so that one opened the other.
pub(super) fn linkify_run(
    buf: &mut Buffer,
    area: Rect,
    at: (usize, usize),
    link: &LinkRun,
) -> bool {
    let (col, row) = at;
    let url = link.url.trim();
    let fits = link.width > 0
        && col + link.width <= usize::from(area.width)
        && row < usize::from(area.height);
    if url.is_empty() || !fits {
        return false;
    }
    let (x, y) = (area.x + col as u16, area.y + row as u16);
    let cells = link.width as u16;
    if text_at(buf, x, y, cells) != link.text {
        return false;
    }
    place_sequence(buf, x, y, cells, &osc8(url, &link.text));
    true
}

/// URL schemes we linkify. Each renders with its visible text identical to the
/// link target, so the on-screen glyphs and the OSC 8 URI always agree (and the
/// [`linkify_run`] guard holds).
const SCHEMES: [&str; 4] = ["https://", "http://", "mailto:", "ftp://"];

/// Word-wrap `lines` into `area`, scrolled by `scroll` rows, with an OSC 8
/// hyperlink on every URL when `enabled`. Returns how far the text can scroll
/// before its last row reaches the bottom of `area`.
pub fn render_linked_paragraph(
    frame: &mut Frame<'_>,
    area: Rect,
    lines: &[Line<'_>],
    scroll: usize,
    enabled: bool,
) -> usize {
    let text = Wrapped::new(lines, area.width);
    let max = text.rows.len().saturating_sub(usize::from(area.height));
    text.render(frame, area, scroll.min(max), enabled);
    max
}

/// Every URL in plain text, in order, deduplicated.
///
/// Same scheme set and same trailing-punctuation trimming as the on-screen
/// linkifier, so what a reader can click and what an "open links" key offers
/// never disagree. Shared with it through [`scan_urls`].
///
/// ```ignore
/// for url in hyperlink::urls_in_text(&message.content) { ... }
/// ```
#[must_use]
pub fn urls_in_text(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out: Vec<String> = Vec::new();
    for (_, _, url) in scan_urls(&chars) {
        for url in targets(&url) {
            if !out.iter().any(|u| u == url) {
                out.push(url.to_string());
            }
        }
    }
    out
}

/// What a run of URL characters opens. Usually itself, but a markdown link
/// labelled with an address (`[https://a.example](https://b.example)`) scans as
/// one run, and opens what is in its parentheses.
fn targets(run: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = run;
    while let Some((_, dest)) = rest.split_once("](") {
        let mut depth = 0usize;
        let end = dest
            .char_indices()
            .find(|(_, c)| {
                match c {
                    '(' => depth += 1,
                    ')' if depth == 0 => return true,
                    ')' => depth -= 1,
                    _ => {}
                }
                false
            })
            .map_or(dest.len(), |(at, _)| at);
        if !dest[..end].is_empty() {
            out.push(&dest[..end]);
        }
        rest = &dest[end..];
    }
    if out.is_empty() {
        out.push(run);
    }
    out
}

/// Scan `chars` for scheme-led URL tokens, as (start index, end index, url).
///
/// The shared core of [`urls_in_text`] and [`super::cells::Wrapped`]: one
/// definition of what a URL is, so the clickable text and the openable list
/// cannot drift.
pub(super) fn scan_urls(chars: &[char]) -> Vec<(usize, usize, String)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if let Some(scheme_len) = scheme_at(chars, i) {
            let mut j = i + scheme_len;
            while j < chars.len() && is_url_char(chars[j]) {
                j += 1;
            }
            // Trim trailing punctuation that usually abuts a URL rather than
            // belonging to it ("(see https://x.com)." -> "https://x.com").
            while j > i + scheme_len && is_trailing_punct(chars[j - 1]) {
                j -= 1;
            }
            if j > i + scheme_len {
                out.push((i, j, chars[i..j].iter().collect()));
                i = j;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// If one of [`SCHEMES`] starts at `chars[i]` (case-insensitive), its char length.
fn scheme_at(chars: &[char], i: usize) -> Option<usize> {
    SCHEMES.iter().find_map(|s| {
        let sc: Vec<char> = s.chars().collect();
        let fits = i + sc.len() <= chars.len();
        if fits
            && chars[i..i + sc.len()]
                .iter()
                .zip(&sc)
                .all(|(a, b)| a.eq_ignore_ascii_case(b))
        {
            Some(sc.len())
        } else {
            None
        }
    })
}

/// Characters allowed inside a URL body: anything printable that isn't
/// whitespace or one of the few delimiters that never appear in a bare URL.
fn is_url_char(c: char) -> bool {
    !c.is_whitespace()
        && !c.is_control()
        && !matches!(c, '<' | '>' | '"' | '{' | '}' | '|' | '\\' | '^' | '`')
}

/// Punctuation trimmed from the tail of a matched URL.
fn is_trailing_punct(c: char) -> bool {
    matches!(
        c,
        '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '"' | ')' | ']' | '}' | '>' | '…'
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Style;

    const ST: &str = "\u{1b}\\"; // string terminator

    #[test]
    fn osc8_wraps_text_in_open_and_close() {
        let seq = osc8("https://x.example/p", "click");
        assert_eq!(
            seq,
            format!("\u{1b}]8;;https://x.example/p{ST}click\u{1b}]8;;{ST}")
        );
    }

    #[test]
    fn osc8_strips_control_chars_to_block_escape_injection() {
        // A malicious URL tries to terminate the OSC early (ESC \) and inject a
        // clear-screen (ESC [ 2 J) plus a BEL. Every control byte is dropped, so
        // the only ESCs left are the ones the builder itself emits, and none of
        // them lead an injected sequence.
        let evil = "http://x\u{1b}\\\u{1b}[2J\u{07}/p";
        let seq = osc8(evil, "label");
        // The builder emits four ESCs: open-OSC, ST, close-OSC, ST. The URL's two
        // injected ESCs are gone, leaving exactly those four.
        assert_eq!(
            seq.matches('\u{1b}').count(),
            4,
            "only the builder's own four ESCs remain: {seq:?}"
        );
        assert!(!seq.contains('\u{07}'), "BEL stripped: {seq:?}");
        assert!(
            !seq.contains("\u{1b}[2J"),
            "the clear-screen escape never forms (no ESC precedes [2J): {seq:?}"
        );
    }

    fn buf_with(text: &str, width: u16) -> Buffer {
        let mut buf = Buffer::empty(Rect::new(0, 0, width, 1));
        buf.set_string(0, 0, text, Style::default());
        buf
    }

    fn run(url: &str, text: &str) -> LinkRun {
        LinkRun {
            row: 0,
            col: 0,
            width: cells::width(text),
            text: text.to_string(),
            url: url.to_string(),
        }
    }

    #[test]
    fn linkify_run_wraps_the_visible_url_and_skips_trailing_cells() {
        let url = "https://x.example/p";
        let mut buf = buf_with("https://x.example/p more", 40);
        let area = buf.area;
        assert!(linkify_run(&mut buf, area, (0, 0), &run(url, url)));

        // The first cell now carries the whole atomic OSC 8 sequence, and says
        // it is one column wide so the diff does not measure the escape bytes.
        let first = buf.cell((0, 0)).unwrap();
        assert_eq!(first.symbol(), osc8(url, url));
        assert_eq!(
            first.diff_option,
            CellDiffOption::ForcedWidth(NonZeroU16::MIN)
        );
        // The remaining covered cells are skipped so the diff won't redraw them.
        let cols = url.len() as u16;
        for x in 1..cols {
            assert!(
                buf.cell((x, 0)).unwrap().diff_option == CellDiffOption::Skip,
                "cell {x} is skipped"
            );
        }
        // The cell just past the link is untouched (not skipped).
        assert!(
            buf.cell((cols, 0)).unwrap().diff_option != CellDiffOption::Skip,
            "cell past the link is live"
        );
    }

    #[test]
    fn a_link_leaves_everything_around_it_on_the_screen() {
        // ratatui took the sequence for a glyph as wide as its bytes and never
        // sent the cells after it, on this row and the ones below.
        let url = format!("https://x.example/{}", "a".repeat(400));
        let area = Rect::new(0, 0, 40, 4);
        let mut next = Buffer::empty(area);
        next.set_string(0, 0, &url[..20], Style::default());
        next.set_string(21, 0, "after", Style::default());
        next.set_string(0, 2, "below", Style::default());
        assert!(linkify_run(&mut next, area, (0, 0), &run(&url, &url[..20])));
        let blank = Buffer::empty(area);
        let sent: Vec<(u16, u16)> = blank.diff(&next).iter().map(|(x, y, _)| (*x, *y)).collect();
        for at in (21..26).map(|x| (x, 0)).chain((0..5).map(|x| (x, 2))) {
            assert!(sent.contains(&at), "{at:?} never reached the terminal");
        }
    }

    #[test]
    fn linkify_run_refuses_a_place_that_shows_something_else() {
        let area = Rect::new(0, 0, 40, 1);
        // Another text altogether.
        let mut buf = buf_with("hello world", 40);
        let url = "https://x.com";
        assert!(!linkify_run(&mut buf, area, (0, 0), &run(url, url)));
        assert_eq!(buf.cell((0, 0)).unwrap().symbol(), "h", "left untouched");
        // A shorter address that the target only begins with.
        let mut buf = buf_with("https://bank.com", 40);
        let evil = "https://bank.com.evil.example/";
        assert!(!linkify_run(&mut buf, area, (0, 0), &run(evil, evil)));
        // Off the edge, or nothing to open.
        let mut buf = buf_with(url, 40);
        assert!(!linkify_run(&mut buf, area, (39, 0), &run(url, url)));
        assert!(!linkify_run(&mut buf, area, (0, 3), &run(url, url)));
        assert!(!linkify_run(&mut buf, area, (0, 0), &run("  ", url)));
    }

    fn draw(lines: &[Line<'_>], scroll: usize) -> Buffer {
        let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 5)).unwrap();
        t.draw(|f| {
            render_linked_paragraph(f, f.area(), lines, scroll, true);
        })
        .unwrap()
        .buffer
        .clone()
    }

    #[test]
    fn a_url_is_linked_where_it_is_drawn() {
        // A width-2 emoji then a label, mirroring the profile website line, on
        // the third row of the text.
        let lines = [
            Line::raw("header"),
            Line::raw(""),
            Line::raw("🔗 site (https://x.com)"),
            Line::raw("just some words, no link here"),
        ];
        let buf = draw(&lines, 0);
        // "🔗"=2 + " "=1 + "site"=4 + " "=1 + "("=1 => column 9, and the
        // trailing parenthesis is not part of the address.
        assert_eq!(
            buf.cell((9, 2)).unwrap().symbol(),
            osc8("https://x.com", "https://x.com")
        );
        let links = buf.content().iter().filter(|c| c.symbol().contains(ESC));
        assert_eq!(links.count(), 1);
    }

    #[test]
    fn a_link_scrolled_out_of_view_is_not_drawn() {
        let mut lines = vec![Line::raw("https://x.example/p")];
        lines.extend((0..9).map(|_| Line::raw("text")));
        let buf = draw(&lines, 3);
        assert!(buf.content().iter().all(|c| !c.symbol().contains(ESC)));
        assert_eq!(buf.cell((0, 0)).unwrap().symbol(), "t");
    }

    #[test]
    fn osc8_bytes_reach_the_crossterm_wire() {
        // The in-memory buffer tests prove the overlay sets the symbol; this
        // proves the real crossterm backend actually EMITS the escape bytes — the
        // diff drives `Print(symbol)` — so a terminal can act on them. The backend
        // is driven directly (not via `Terminal`) so the test needs no TTY: a real
        // `Terminal` would query the terminal size and fail in headless CI.
        use ratatui::backend::{Backend, CrosstermBackend};
        use std::cell::RefCell;
        use std::rc::Rc;

        #[derive(Clone)]
        struct Sink(Rc<RefCell<Vec<u8>>>);
        impl std::io::Write for Sink {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.borrow_mut().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        // Paint the URL glyphs into a buffer (as a paragraph would), then overlay.
        let area = Rect::new(0, 0, 30, 1);
        let url = "https://x.example/page";
        let prev = Buffer::empty(area);
        let mut next = Buffer::empty(area);
        next.set_string(2, 0, url, Style::default());
        assert!(linkify_run(&mut next, area, (2, 0), &run(url, url)));

        // Drive the crossterm backend with the diff and capture what it writes.
        let sink = Sink(Rc::new(RefCell::new(Vec::new())));
        let mut backend = CrosstermBackend::new(sink.clone());
        backend.draw(prev.diff(&next).into_iter()).unwrap();
        backend.flush().unwrap();

        let bytes = sink.0.borrow().clone();
        let wire = String::from_utf8_lossy(&bytes);
        assert!(
            wire.contains("\u{1b}]8;;https://x.example/page\u{1b}\\"),
            "OSC 8 open sequence must be written to the terminal: {wire:?}"
        );
    }

    #[test]
    fn a_link_labelled_with_another_address_opens_its_target() {
        for (text, want) in [
            (
                "[https://bank.example](https://evil.example/x) ok",
                vec!["https://evil.example/x"],
            ),
            (
                "[https://a.example](https://b.example/a_(b))[https://c.example](https://d.example)",
                vec!["https://b.example/a_(b)", "https://d.example"],
            ),
            ("(see https://x.example/page).", vec!["https://x.example/page"]),
            ("[docs](https://x.example/page)", vec!["https://x.example/page"]),
        ] {
            assert_eq!(urls_in_text(text), want, "{text}");
        }
    }
}
