//! Measuring and wrapping text the way the terminal shows it.
//!
//! ratatui draws one grapheme cluster per step, and a cluster's width is not
//! the sum of its characters' widths: `❤️` is a one-column heart plus a
//! zero-column selector that together take two, and a family emoji is five
//! characters in two columns. Anything that budgets columns character by
//! character disagrees with what is drawn, and text runs off the edge of its
//! pane. Everything here counts clusters, with ratatui's own width rule.
use ratatui::buffer::CellWidth;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use unicode_segmentation::UnicodeSegmentation;

/// What a tab is drawn as. Fixed, so a cluster's width depends on nothing else.
const TAB: &str = "    ";
/// Columns a tab takes.
pub const TAB_WIDTH: usize = TAB.len();

/// Zero-width space: draws nothing, and marks a place a line may break.
const ZERO_WIDTH_SPACE: &str = "\u{200b}";

/// The grapheme clusters of `s`, in order.
pub fn graphemes(s: &str) -> impl DoubleEndedIterator<Item = &str> {
    s.graphemes(true)
}

/// Columns one grapheme cluster takes. A control character takes none, since
/// ratatui drops it; a tab takes [`TAB_WIDTH`] and has to be drawn as that many
/// spaces.
#[must_use]
pub fn cluster_width(cluster: &str) -> usize {
    if cluster == "\t" {
        TAB_WIDTH
    } else if cluster.contains(char::is_control) {
        0
    } else {
        usize::from(cluster.cell_width())
    }
}

/// A cluster as it is drawn: a tab as the spaces it is counted as.
#[must_use]
pub fn shown(cluster: &str) -> &str {
    if cluster == "\t" {
        TAB
    } else {
        cluster
    }
}

/// A cluster and its columns, or only its first character when the whole of it
/// is wider than a row: a kana can carry any number of marks, each of which
/// takes a column of its own.
fn fitting(cluster: &str, width: usize) -> (&str, usize) {
    let cells = cluster_width(cluster);
    match cluster.char_indices().nth(1) {
        Some((end, _)) if cells > width => {
            let base = &cluster[..end];
            (base, cluster_width(base))
        }
        _ => (cluster, cells),
    }
}

/// Columns `s` takes on one row.
#[must_use]
pub fn width(s: &str) -> usize {
    graphemes(s).map(cluster_width).sum()
}

/// One grapheme cluster of a character slice: how many characters it is made
/// of, and how many columns it takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cluster {
    pub chars: usize,
    pub width: usize,
}

/// The clusters of a character slice, for text that is kept and indexed by
/// character. Their `chars` add up to `chars.len()`.
#[must_use]
pub fn clusters(chars: &[char]) -> Vec<Cluster> {
    // Plain ASCII is the common case and needs no segmentation: every
    // character is its own cluster (CR LF is one, but no line holds either).
    if chars.iter().all(|c| c.is_ascii() && *c != '\r') {
        return chars
            .iter()
            .map(|c| Cluster {
                chars: 1,
                width: match c {
                    '\t' => TAB_WIDTH,
                    c if c.is_ascii_control() => 0,
                    _ => 1,
                },
            })
            .collect();
    }
    let text: String = chars.iter().collect();
    graphemes(&text)
        .map(|g| Cluster {
            chars: g.chars().count(),
            width: cluster_width(g),
        })
        .collect()
}

/// One cluster of a styled line, ready to be placed on a row.
struct Piece<'a> {
    symbol: &'a str,
    style: Style,
    width: usize,
    /// Index of its first character in the line, and one past its last.
    chars: (usize, usize),
}

impl Piece<'_> {
    /// Whether a row may end after this. A no-break space is not a place to
    /// break, whatever Unicode calls it.
    fn is_gap(&self) -> bool {
        self.symbol == "\t"
            || (self.symbol != "\u{a0}" && self.symbol.chars().all(char::is_whitespace))
    }
}

/// Part of a link as it landed on one row: which columns, what they show, and
/// what it opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkRun {
    pub row: usize,
    pub col: usize,
    pub width: usize,
    /// The text drawn there, checked against the screen before linking it.
    pub text: String,
    pub url: String,
}

/// Styled text wrapped to a width, one [`Line`] per screen row.
///
/// This replaces `Paragraph::wrap` for anything another member wrote, for two
/// reasons. ratatui's word wrapper can produce a row wider than its area when
/// zero-width characters precede a word of wide ones, and then panics drawing
/// it, so a post could close the client of everyone who opened it. And it does
/// not say where anything landed, so every screen that had to know (how far to
/// scroll, where a reply starts, where a link sits) estimated it, and was
/// wrong on long posts.
#[derive(Debug, Default)]
pub struct Wrapped {
    pub rows: Vec<Line<'static>>,
    /// The row each logical line starts on.
    starts: Vec<usize>,
    /// Every URL in the text, by where it landed. A URL too long for one row
    /// has a run on each row it covers.
    pub links: Vec<LinkRun>,
}

impl Wrapped {
    #[must_use]
    pub fn new(lines: &[Line<'_>], width: u16) -> Self {
        let mut out = Self::default();
        for line in lines {
            out.starts.push(out.rows.len());
            out.push_line(line, usize::from(width.max(1)));
        }
        out
    }

    /// The row logical line `index` starts on; past the last line, the end.
    #[must_use]
    pub fn row_of(&self, index: usize) -> usize {
        self.starts.get(index).copied().unwrap_or(self.rows.len())
    }

    fn push_line(&mut self, line: &Line<'_>, width: usize) {
        let mut chars: Vec<char> = Vec::new();
        let mut pieces: Vec<Piece<'_>> = Vec::new();
        // Pieces of the current row group: a newline inside a span ends one.
        let mut breaks: Vec<usize> = Vec::new();
        for span in &line.spans {
            for symbol in graphemes(&span.content) {
                let from = chars.len();
                chars.extend(symbol.chars());
                if matches!(symbol, "\n" | "\r\n" | "\r") {
                    breaks.push(pieces.len());
                    continue;
                }
                let (symbol, cells) = fitting(symbol, width);
                // Nothing to draw, or nowhere to draw it. A zero-width space is
                // kept to break at and dropped when the row is built.
                if cells > width || (cells == 0 && symbol != ZERO_WIDTH_SPACE) {
                    continue;
                }
                pieces.push(Piece {
                    symbol,
                    style: span.style,
                    width: cells,
                    chars: (from, chars.len()),
                });
            }
        }
        let urls = super::hyperlink::scan_urls(&chars);
        let mut from = 0;
        for to in breaks.into_iter().chain([pieces.len()]) {
            for row in wrap_pieces(&pieces[from..to], width) {
                self.push_row(line, &pieces[from..to][row], &urls);
            }
            from = to;
        }
    }

    fn push_row(&mut self, line: &Line<'_>, pieces: &[Piece<'_>], urls: &[(usize, usize, String)]) {
        let row = self.rows.len();
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut run: Option<(Style, String)> = None;
        let mut col = 0;
        let mut link: Option<(usize, LinkRun)> = None;
        for piece in pieces {
            if piece.width == 0 {
                continue;
            }
            let text = shown(piece.symbol);
            let url = urls
                .iter()
                .position(|(i, j, _)| *i <= piece.chars.0 && piece.chars.1 <= *j);
            match (&mut link, url) {
                (Some((open, run)), Some(url)) if *open == url => {
                    run.width += piece.width;
                    run.text.push_str(text);
                }
                (open, url) => {
                    self.links.extend(open.take().map(|(_, run)| run));
                    *open = url.map(|url| {
                        (
                            url,
                            LinkRun {
                                row,
                                col,
                                width: piece.width,
                                text: text.to_string(),
                                url: urls[url].2.clone(),
                            },
                        )
                    });
                }
            }
            match &mut run {
                Some((style, buf)) if *style == piece.style => buf.push_str(text),
                _ => {
                    spans.extend(run.take().map(|(style, buf)| Span::styled(buf, style)));
                    run = Some((piece.style, text.to_string()));
                }
            }
            col += piece.width;
        }
        self.links.extend(link.map(|(_, run)| run));
        spans.extend(run.map(|(style, buf)| Span::styled(buf, style)));
        let mut out = Line::from(spans).style(line.style);
        out.alignment = line.alignment;
        // The columns above are counted from the left edge.
        if !matches!(line.alignment, None | Some(Alignment::Left)) {
            self.links.retain(|l| l.row != row);
        }
        self.rows.push(out);
    }

    /// Draw the rows from `scroll` on into `area`, and make every URL on them
    /// clickable when `links` is set.
    pub fn render(&self, frame: &mut Frame<'_>, area: Rect, scroll: usize, links: bool) {
        let from = scroll.min(self.rows.len());
        let to = (from + usize::from(area.height)).min(self.rows.len());
        frame.render_widget(Paragraph::new(self.rows[from..to].to_vec()), area);
        if !links {
            return;
        }
        for link in &self.links {
            if (from..to).contains(&link.row) {
                super::hyperlink::linkify_run(
                    frame.buffer_mut(),
                    area,
                    (link.col, link.row - from),
                    link,
                );
            }
        }
    }
}

/// Break `pieces` into rows of at most `width` columns, as ranges.
///
/// A row ends after the last gap that fits, and a word wider than the whole row
/// is cut at the edge. The gap a row breaks at does not start the next one, so
/// wrapped prose stays flush; leading spaces of the line itself are kept, since
/// they are indentation.
fn wrap_pieces(pieces: &[Piece<'_>], width: usize) -> Vec<std::ops::Range<usize>> {
    let mut rows = Vec::new();
    let mut start = 0;
    let mut used = 0;
    // One past the last gap on the current row.
    let mut gap = None;
    let mut i = 0;
    while i < pieces.len() {
        let piece = &pieces[i];
        if used + piece.width > width {
            let (end, mut next) = match gap {
                _ if piece.is_gap() => (i, i),
                Some(gap) => (gap, gap),
                None => (i, i),
            };
            while piece.is_gap() && next < pieces.len() && pieces[next].is_gap() {
                next += 1;
            }
            rows.push(start..end);
            if next == pieces.len() {
                return rows;
            }
            (start, i, used, gap) = (next, next, 0, None);
            continue;
        }
        used += piece.width;
        i += 1;
        if piece.is_gap() || piece.symbol == ZERO_WIDTH_SPACE {
            gap = Some(i);
        }
    }
    rows.push(start..pieces.len());
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wrapped(text: &str, width: u16) -> Vec<String> {
        // Not `Line::raw`, which drops the line breaks.
        Wrapped::new(&[Line::from(Span::raw(text.to_string()))], width)
            .rows
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn a_cluster_is_measured_as_the_glyph_it_draws() {
        for (text, cells) in [
            ("abc", 3),
            ("漢字", 4),
            ("\u{2764}\u{fe0f}", 2),
            ("\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}", 2),
            ("e\u{301}", 1),
            ("\t", TAB_WIDTH),
            ("a\u{1b}b\0", 2),
        ] {
            assert_eq!(width(text), cells, "{text:?}");
            let chars: Vec<char> = text.chars().collect();
            let found = clusters(&chars);
            assert_eq!(found.iter().map(|c| c.width).sum::<usize>(), cells);
            assert_eq!(found.iter().map(|c| c.chars).sum::<usize>(), chars.len());
        }
    }

    #[test]
    fn prose_breaks_at_its_spaces_and_a_long_word_at_the_edge() {
        assert_eq!(wrapped("aaa bbb ccc", 7), ["aaa bbb", "ccc"]);
        assert_eq!(wrapped("aaa    bbb", 3), ["aaa", "bbb"]);
        assert_eq!(wrapped("abcdefgh", 3), ["abc", "def", "gh"]);
        assert_eq!(wrapped("ab cdefgh", 4), ["ab ", "cdef", "gh"]);
        assert_eq!(wrapped("  two in", 5), ["  two", "in"]);
        assert_eq!(wrapped("", 5), [""]);
        assert_eq!(wrapped("a\tb", 9), ["a    b"], "a tab keeps words apart");
        assert_eq!(wrapped("a\nb\r\nc", 9), ["a", "b", "c"]);
        assert_eq!(wrapped(&format!("aｶ{}", "ﾞ".repeat(40)), 9), ["aｶ"]);
        assert_eq!(
            wrapped("a\u{a0}b c", 3),
            ["a\u{a0}b", "c"],
            "a no-break space holds its words together"
        );
    }

    /// No row may be wider than its pane, and no drawn character may go
    /// missing, whatever the text is made of.
    #[test]
    fn every_row_fits_and_nothing_is_lost() {
        let alphabet = [
            "a",
            " ",
            "漢",
            "🙂",
            "\u{200b}",
            "\u{2060}",
            "\u{2764}\u{fe0f}",
            "ﾞ",
            "\u{301}",
            "\t",
        ];
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        for _ in 0..3_000 {
            let text: String = (0..next(60)).map(|_| alphabet[next(10)]).collect();
            let width = 2 + next(12);
            let out = Wrapped::new(&[Line::raw(text.clone())], width as u16);
            for row in &out.rows {
                let row = row.to_string();
                assert!(
                    super::width(&row) <= width,
                    "{row:?} in {width} of {text:?}"
                );
            }
            let solid = |s: &str| -> String {
                s.chars()
                    .filter(|c| matches!(c, 'a' | '漢' | '🙂' | '\u{2764}'))
                    .collect()
            };
            let drawn: String = out.rows.iter().map(ToString::to_string).collect();
            assert_eq!(solid(&drawn), solid(&text), "{text:?} in {width}");
        }
    }

    #[test]
    fn a_url_cut_by_the_edge_is_one_link_on_every_row_it_covers() {
        let text = "see https://x.example/page now";
        let out = Wrapped::new(&[Line::raw("first"), Line::raw(text)], 14);
        let url = "https://x.example/page";
        assert!(out.links.iter().all(|l| l.url == url));
        let shown: String = out.links.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(shown, url);
        for link in &out.links {
            let row = out.rows[link.row].to_string();
            assert_eq!(&row[link.col..link.col + link.width], link.text);
        }
        assert_eq!(out.row_of(1), 1);
        assert_eq!(out.row_of(9), out.rows.len());
    }
}
