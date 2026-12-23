//! Minimal markdown → ratatui Lines renderer.
//!
//! Handles the subset of GitHub-flavored markdown that appears in cyberspace.online
//! posts: headings, bold/italic, strikethrough, inline code, code blocks, lists,
//! blockquotes, links (the visible text, then the bare URL on its own line),
//! soft/hard breaks, and `@mention` highlighting. HTML, tables, footnotes, and
//! other advanced features are rendered as the text they were typed as.
use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::theme::Theme;

/// A parser with the one GitHub extension Cyberspace text actually uses:
/// `~strikethrough~` (single or double tildes). Without it the markers render
/// literally, which is how a struck-out word ended up drawn as `~word~`.
fn parser(input: &str) -> Parser<'_> {
    Parser::new_ext(input, Options::ENABLE_STRIKETHROUGH)
}

/// Whether [`render_markdown`] surfaces an image's destination URL below the
/// `[image]` placeholder. Contexts that draw the image as terminal graphics (the
/// post detail, which now renders images inline) pass [`ImageUrls::Hide`];
/// contexts that only show the placeholder (journal entries) pass
/// [`ImageUrls::Show`] so the URL is visible and the terminal's own URL detection
/// makes it clickable.
///
/// Surfaced URLs are safe to render as text: ratatui's `Span::styled_graphemes`
/// filters every grapheme containing a control char, so escape/OSC-8 sequences in
/// a malicious URL are stripped before they reach the terminal. The OSC 8
/// hyperlink overlay ([`super::hyperlink`]) writes the URL into a cell symbol,
/// which bypasses that filter, so it strips control chars itself.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ImageUrls {
    /// Surface the URL on its own line below the placeholder (visible/clickable).
    Show,
    /// Suppress the URL — the image itself is drawn elsewhere.
    Hide,
}

/// What inline markdown does to a run of characters.
///
/// Deliberately not a `Style`: the caller composes this with whatever the
/// message's own text styles already did (a per-character rainbow, a spoiler
/// mask), and it needs to know *what* the markup meant, not just how it looked.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InlineMark {
    /// `**strong**`.
    pub strong: bool,
    /// `*emphasis*` or `_emphasis_`.
    pub emphasis: bool,
    /// `~strikethrough~` or `~~strikethrough~~`.
    pub strikethrough: bool,
    /// `` `code` ``.
    pub code: bool,
    /// Inside a `[link](url)` or a bare URL.
    pub link: bool,
}

impl InlineMark {
    /// Whether this run carries any markup at all.
    #[must_use]
    pub fn is_plain(self) -> bool {
        self == Self::default()
    }
}

/// Parse *inline* markdown, returning the text with its markers removed and a
/// per-character record of what each character was marked with.
///
/// **Inline only, and that is the whole point.** A chat message is not a
/// document: a line beginning `#`, `-`, `>` or ``` must render literally rather
/// than becoming a heading, a list, a quote or a code fence, and a newline in
/// the middle of a message must stay a newline rather than being reflowed into
/// a paragraph. So each line is parsed on its own, only inline constructs are
/// honoured, and the line structure is preserved exactly.
///
/// The per-character vector (rather than ranges) is what lets the caller wrap
/// the text afterwards without having to map ranges across the wrap: a wrapped
/// row is a slice of characters, and its marks are the matching slice.
///
/// ```ignore
/// let (text, marks) = markdown::inline_marks("a **bold** word");
/// assert_eq!(text, "a bold word");
/// ```
#[must_use]
pub fn inline_marks(input: &str) -> (String, Vec<InlineMark>) {
    let mut text = String::new();
    let mut marks: Vec<InlineMark> = Vec::new();
    for (i, line) in input.split('\n').enumerate() {
        if i > 0 {
            text.push('\n');
            marks.push(InlineMark::default());
        }
        push_line(line, &mut text, &mut marks);
    }
    (text, marks)
}

/// Parse one line's inline markup into `text`/`marks`.
///
/// Uses `pulldown_cmark` for the inline grammar, but takes only the inline
/// events: a block event that is not the single wrapping paragraph means the
/// line looked like a block to the parser, and the line is emitted verbatim
/// instead. That is the guard that keeps `# not a heading` and `- not a list`
/// rendering as typed.
fn push_line(line: &str, text: &mut String, marks: &mut Vec<InlineMark>) {
    let verbatim = |text: &mut String, marks: &mut Vec<InlineMark>| {
        for c in line.chars() {
            text.push(c);
            marks.push(InlineMark::default());
        }
    };
    if line.trim().is_empty() {
        verbatim(text, marks);
        return;
    }
    let mut cur = InlineMark::default();
    let mut out = String::new();
    let mut out_marks: Vec<InlineMark> = Vec::new();
    let mut depth_paragraph = 0usize;
    // An open link's destination, and where its label starts in `out`.
    let mut link: Option<(String, usize)> = None;
    for ev in parser(line) {
        match ev {
            Event::Start(Tag::Paragraph) => depth_paragraph += 1,
            Event::End(TagEnd::Paragraph) => {}
            Event::Start(Tag::Strong) => cur.strong = true,
            Event::End(TagEnd::Strong) => cur.strong = false,
            Event::Start(Tag::Emphasis) => cur.emphasis = true,
            Event::End(TagEnd::Emphasis) => cur.emphasis = false,
            Event::Start(Tag::Strikethrough) => cur.strikethrough = true,
            Event::End(TagEnd::Strikethrough) => cur.strikethrough = false,
            Event::Start(Tag::Link { dest_url, .. }) => {
                cur.link = true;
                link = Some((dest_url.trim().to_string(), out.len()));
            }
            Event::End(TagEnd::Link) => {
                // A label that is itself an address has to be the one the link
                // opens. When it is not, show the one that is.
                if let Some((url, from)) = link.take() {
                    let label = out[from..].to_string();
                    if !super::hyperlink::urls_in_text(&label).is_empty()
                        && !link_suffix_redundant(&label, &url)
                    {
                        for c in format!(" ({url})").chars() {
                            out.push(c);
                            out_marks.push(cur);
                        }
                    }
                }
                cur.link = false;
            }
            Event::Text(t) => {
                for c in t.chars() {
                    out.push(c);
                    out_marks.push(cur);
                }
            }
            Event::Code(t) => {
                let mut m = cur;
                m.code = true;
                for c in t.chars() {
                    out.push(c);
                    out_marks.push(m);
                }
            }
            // Anything else means this line is not a plain paragraph of inline
            // content: a heading, list, quote, fence, rule, image or raw HTML.
            // Emit the line as typed rather than reinterpreting it.
            _ => {
                verbatim(text, marks);
                return;
            }
        }
    }
    if depth_paragraph != 1 {
        verbatim(text, marks);
        return;
    }
    text.push_str(&out);
    marks.extend(out_marks);
}

/// Render markdown source into a vector of styled ratatui lines. Image URLs are
/// surfaced as plain text (see [`ImageUrls`]); use [`render_markdown_with`] to
/// suppress them where the image is drawn as graphics. URLs in the result are
/// made clickable by the rendering screen via [`super::hyperlink`].
pub fn render_markdown(input: &str, theme: &Theme) -> Vec<Line<'static>> {
    render_markdown_with(input, theme, ImageUrls::Show)
}

/// Render markdown, choosing whether image placeholders carry their URL.
pub fn render_markdown_with(
    input: &str,
    theme: &Theme,
    image_urls: ImageUrls,
) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut current_line: Vec<Span<'static>> = Vec::new();
    let mut style_stack: Vec<Style> = vec![theme.base()];
    // Every open list, with the next number of a numbered one.
    let mut lists: Vec<Option<u64>> = Vec::new();
    let mut in_code_block = false;
    let mut blockquote_depth: u32 = 0;
    // While inside an image tag, accumulate the alt text so the placeholder can
    // carry it (the alt is the only accessible description of the image), and
    // hold the destination URL so it can be surfaced after the placeholder.
    let mut image_alt: Option<String> = None;
    let mut image_url: Option<String> = None;
    // While inside a link, hold the destination URL and accumulate the visible
    // text so the closing tag can surface the URL on its own line — unless the
    // text already conveys the URL (autolinks), which would render it twice.
    let mut link_url: Option<String> = None;
    let mut link_text = String::new();

    for event in parser(input) {
        match event {
            Event::Start(Tag::Image { dest_url, .. }) => {
                // Capture the alt text and URL; the placeholder is emitted at End.
                image_alt = Some(String::new());
                image_url = Some(dest_url.to_string());
            }
            Event::End(TagEnd::Image) => {
                let alt = image_alt.take().unwrap_or_default();
                current_line.push(Span::styled(
                    image_placeholder(&alt),
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::UNDERLINED),
                ));
                // Where the image isn't drawn as graphics (journal), surface its
                // URL on its own line so it's visible and the terminal can make it
                // clickable. The post detail passes `Hide`: it draws the image
                // inline in the body itself.
                if let Some(url) = image_url.take() {
                    if image_urls == ImageUrls::Show && !url.trim().is_empty() {
                        surface_url(&url, &mut current_line, &mut out, blockquote_depth, theme);
                    }
                }
            }
            Event::Start(Tag::Link { dest_url, .. }) => {
                style_stack.push(
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::UNDERLINED),
                );
                link_url = Some(dest_url.to_string());
                link_text.clear();
            }
            Event::End(TagEnd::Link) => {
                style_stack.pop();
                if let Some(url) = link_url.take() {
                    let text = std::mem::take(&mut link_text);
                    if !url.trim().is_empty() && !link_suffix_redundant(&text, &url) {
                        surface_url(&url, &mut current_line, &mut out, blockquote_depth, theme);
                    }
                }
            }
            // Code keeps its lines, blank ones included, and nothing in it is a
            // mention.
            Event::Text(t) if in_code_block => {
                let style = current_style(&style_stack, theme);
                literal_lines(
                    &t,
                    |part| vec![Span::styled(part.to_string(), style)],
                    &mut current_line,
                    &mut out,
                    blockquote_depth,
                    theme,
                );
            }
            // HTML is not interpreted here, and dropping it hid whatever its
            // author put in it from everyone reading in a terminal.
            Event::Html(t) => {
                let style = current_style(&style_stack, theme);
                literal_lines(
                    &t,
                    |part| mention_aware_spans(part, style, theme),
                    &mut current_line,
                    &mut out,
                    blockquote_depth,
                    theme,
                );
            }
            Event::Start(tag) => {
                in_code_block |= matches!(tag, Tag::CodeBlock(_));
                handle_start(
                    tag,
                    theme,
                    &mut current_line,
                    &mut out,
                    &mut style_stack,
                    &mut lists,
                    &mut blockquote_depth,
                );
            }
            Event::End(end) => {
                in_code_block &= !matches!(end, TagEnd::CodeBlock);
                handle_end(
                    end,
                    theme,
                    &mut current_line,
                    &mut out,
                    &mut style_stack,
                    &mut lists,
                    &mut blockquote_depth,
                );
            }
            Event::Text(t) | Event::InlineHtml(t) => {
                if let Some(alt) = &mut image_alt {
                    alt.push_str(t.as_ref());
                } else {
                    if link_url.is_some() {
                        link_text.push_str(t.as_ref());
                    }
                    let style = current_style(&style_stack, theme);
                    for span in mention_aware_spans(t.as_ref(), style, theme) {
                        current_line.push(span);
                    }
                }
            }
            Event::Code(t) => {
                // Inside an image's alt, or a link's visible text, the code
                // content is part of the accumulated string used for the
                // placeholder / autolink-dedup comparison.
                if let Some(alt) = &mut image_alt {
                    alt.push_str(t.as_ref());
                } else {
                    if link_url.is_some() {
                        link_text.push_str(t.as_ref());
                    }
                    current_line.push(Span::styled(
                        format!("`{t}`"),
                        Style::default().fg(theme.accent),
                    ));
                }
            }
            Event::SoftBreak => {
                flush(&mut current_line, &mut out, blockquote_depth, theme);
            }
            Event::HardBreak => {
                flush(&mut current_line, &mut out, blockquote_depth, theme);
            }
            Event::Rule => {
                flush(&mut current_line, &mut out, blockquote_depth, theme);
                out.push(Line::from(Span::styled(
                    "────────────────────────────",
                    theme.muted_style(),
                )));
            }
            _ => {}
        }
    }
    flush(&mut current_line, &mut out, blockquote_depth, theme);
    out
}

/// A single-line plain-text preview of post content for list views: markdown is
/// flattened to text, image links are dropped, whitespace is collapsed, and the
/// result is truncated. Returns empty for image-only / empty posts — list items
/// flag the presence of an image separately (via `images::has_image`), which
/// also catches attachment images this can't see.
pub fn content_preview(content: &str, max: usize) -> String {
    let mut text = String::new();
    let mut in_image = false;
    for ev in parser(content) {
        match ev {
            Event::Start(Tag::Image { .. }) => in_image = true,
            Event::End(TagEnd::Image) => in_image = false,
            Event::Text(t) | Event::Code(t) | Event::Html(t) | Event::InlineHtml(t)
                if !in_image =>
            {
                text.push_str(&t);
            }
            Event::SoftBreak
            | Event::HardBreak
            | Event::End(
                TagEnd::Paragraph | TagEnd::Heading(_) | TagEnd::Item | TagEnd::CodeBlock,
            ) => text.push(' '),
            _ => {}
        }
    }
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return String::new();
    }
    super::text::truncate_to_width(&collapsed, max)
}

/// Build the inline image placeholder, carrying a (capped) alt description when
/// the markdown provided one: `[image: a sunset]` or `[image]`.
fn image_placeholder(alt: &str) -> String {
    let alt = alt.trim();
    if alt.is_empty() {
        "[image]".to_string()
    } else {
        format!("[image: {}]", super::text::truncate_to_width(alt, 60))
    }
}

fn handle_start(
    tag: Tag<'_>,
    theme: &Theme,
    line: &mut Vec<Span<'static>>,
    out: &mut Vec<Line<'static>>,
    stack: &mut Vec<Style>,
    lists: &mut Vec<Option<u64>>,
    blockquote_depth: &mut u32,
) {
    match tag {
        Tag::Heading { level, .. } => {
            flush(line, out, *blockquote_depth, theme);
            let style = match level {
                HeadingLevel::H1 => theme
                    .accent_style()
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
                _ => theme.accent_style().add_modifier(Modifier::BOLD),
            };
            stack.push(style);
            let prefix = "#".repeat(level as usize);
            line.push(Span::styled(format!("{prefix} "), theme.muted_style()));
        }
        Tag::Emphasis => stack.push(current_style(stack, theme).add_modifier(Modifier::ITALIC)),
        Tag::Strong => stack.push(current_style(stack, theme).add_modifier(Modifier::BOLD)),
        Tag::Strikethrough => {
            stack.push(current_style(stack, theme).add_modifier(Modifier::CROSSED_OUT));
        }
        Tag::CodeBlock(_) => {
            flush(line, out, *blockquote_depth, theme);
            stack.push(Style::default().fg(theme.accent));
        }
        Tag::List(start) => lists.push(start),
        Tag::Item => {
            flush(line, out, *blockquote_depth, theme);
            let indent = "  ".repeat(lists.len().saturating_sub(1));
            let marker = match lists.last_mut() {
                Some(Some(number)) => {
                    let marker = format!("{indent}{number}. ");
                    *number = number.saturating_add(1);
                    marker
                }
                _ => format!("{indent}• "),
            };
            line.push(Span::styled(marker, theme.muted_style()));
        }
        Tag::BlockQuote(_) => {
            flush(line, out, *blockquote_depth, theme);
            *blockquote_depth += 1;
            stack.push(theme.muted_style().add_modifier(Modifier::ITALIC));
        }
        // Links and images are handled inline in `render_markdown_with` so they
        // can surface the destination URL.
        _ => {}
    }
}

/// Surface a link/image's destination `url` on its own line. Flushes whatever
/// text precedes it (the link text or `[image]` placeholder) as a finished line,
/// then emits the bare URL — indented, in the accent colour rather than muted —
/// alone on the next line. On its own line the URL can't be wrapped mid-string
/// across two rows, so the terminal's URL detector links the whole thing (a
/// wrapped URL is unclickable in every terminal); the rendering screen also
/// overlays a proper OSC 8 hyperlink onto it via [`super::hyperlink`].
fn surface_url(
    url: &str,
    line: &mut Vec<Span<'static>>,
    out: &mut Vec<Line<'static>>,
    blockquote_depth: u32,
    theme: &Theme,
) {
    flush(line, out, blockquote_depth, theme);
    let mut url_line = vec![Span::styled(
        format!("  {}", url.trim()),
        Style::default().fg(theme.accent),
    )];
    flush(&mut url_line, out, blockquote_depth, theme);
}

/// Whether the link's visible `text` already conveys the `url`, so surfacing the
/// URL again would render it twice. Covers plain autolinks (`<https://x>` → text
/// == url) and email autolinks (`<a@b>` → text `a@b`, url `mailto:a@b`).
fn link_suffix_redundant(text: &str, url: &str) -> bool {
    let text = text.trim();
    let url = url.trim();
    text == url || url.strip_prefix("mailto:").is_some_and(|addr| addr == text)
}

fn handle_end(
    end: TagEnd,
    theme: &Theme,
    line: &mut Vec<Span<'static>>,
    out: &mut Vec<Line<'static>>,
    stack: &mut Vec<Style>,
    lists: &mut Vec<Option<u64>>,
    blockquote_depth: &mut u32,
) {
    match end {
        TagEnd::Heading(_) => {
            stack.pop();
            flush(line, out, *blockquote_depth, theme);
            out.push(Line::from(""));
        }
        TagEnd::Paragraph => {
            flush(line, out, *blockquote_depth, theme);
            out.push(Line::from(""));
        }
        TagEnd::CodeBlock => {
            flush(line, out, *blockquote_depth, theme);
            stack.pop();
            out.push(Line::from(""));
        }
        TagEnd::HtmlBlock => {
            flush(line, out, *blockquote_depth, theme);
            out.push(Line::from(""));
        }
        TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
            stack.pop();
        }
        TagEnd::List(_) => {
            lists.pop();
            flush(line, out, *blockquote_depth, theme);
        }
        TagEnd::Item => {
            flush(line, out, *blockquote_depth, theme);
        }
        TagEnd::BlockQuote(_) => {
            flush(line, out, *blockquote_depth, theme);
            if *blockquote_depth > 0 {
                *blockquote_depth -= 1;
            }
            stack.pop();
        }
        _ => {}
    }
}

/// Add text that keeps its own line breaks. A blank line is a line too, which
/// [`flush`] would skip.
fn literal_lines(
    text: &str,
    spans: impl Fn(&str) -> Vec<Span<'static>>,
    line: &mut Vec<Span<'static>>,
    out: &mut Vec<Line<'static>>,
    blockquote_depth: u32,
    theme: &Theme,
) {
    for (i, part) in text.split('\n').enumerate() {
        if i > 0 {
            if line.is_empty() {
                line.push(Span::raw(""));
            }
            flush(line, out, blockquote_depth, theme);
        }
        if !part.is_empty() {
            line.extend(spans(part));
        }
    }
}

fn flush(
    line: &mut Vec<Span<'static>>,
    out: &mut Vec<Line<'static>>,
    blockquote_depth: u32,
    theme: &Theme,
) {
    if line.is_empty() {
        // Even on soft-break inside a blockquote, emit a continuation prefix-less
        // empty line so the visual gap matches the source.
        return;
    }
    let mut spans = std::mem::take(line);
    if blockquote_depth > 0 {
        let prefix = "│ ".repeat(blockquote_depth as usize);
        spans.insert(0, Span::styled(prefix, theme.muted_style()));
    }
    out.push(Line::from(spans));
}

fn current_style(stack: &[Style], theme: &Theme) -> Style {
    *stack.last().unwrap_or(&theme.base())
}

/// Split text on `@mention` boundaries and apply the accent style to mentions.
/// Returns an iterator of styled spans.
fn mention_aware_spans(text: &str, base: Style, theme: &Theme) -> Vec<Span<'static>> {
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut buf = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '@' {
            let mut mention = String::from('@');
            while let Some(&next) = chars.peek() {
                if next.is_ascii_alphanumeric() || next == '_' {
                    mention.push(next);
                    chars.next();
                } else {
                    break;
                }
            }
            if mention.len() > 1 {
                if !buf.is_empty() {
                    out.push(Span::styled(std::mem::take(&mut buf), base));
                }
                out.push(Span::styled(
                    mention,
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD),
                ));
                continue;
            } else {
                buf.push(c);
            }
        } else {
            buf.push(c);
        }
    }
    if !buf.is_empty() {
        out.push(Span::styled(buf, base));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat_text(lines: &[Line<'_>]) -> String {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<Vec<_>>()
                    .join("")
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn inline_markup_is_honoured_and_its_markers_removed() {
        let (text, marks) = inline_marks("a **bold** and `code` word");
        assert_eq!(text, "a bold and code word");
        let at = |needle: &str| text.find(needle).unwrap();
        assert!(marks[at("bold")].strong);
        assert!(marks[at("code")].code);
        assert!(marks[at("word")].is_plain());
        assert_eq!(marks.len(), text.chars().count(), "one mark per character");
    }

    #[test]
    fn strikethrough_is_honoured_with_one_tilde_or_two() {
        for (input, struck) in [("a ~gone~ word", "gone"), ("a ~~gone~~ word", "gone")] {
            let (text, marks) = inline_marks(input);
            assert_eq!(text, "a gone word", "{input:?} keeps no tildes");
            assert!(marks[text.find(struck).unwrap()].strikethrough, "{input:?}");
            assert!(marks[text.find("word").unwrap()].is_plain(), "{input:?}");
        }
        // A lone tilde is just a tilde.
        let (text, marks) = inline_marks("~5 minutes");
        assert_eq!(text, "~5 minutes");
        assert!(marks.iter().all(|m| m.is_plain()));
    }

    #[test]
    fn a_line_that_looks_like_a_block_renders_as_typed() {
        // The whole reason this is inline-only: a chat message beginning with
        // one of these is a message, not a document.
        for line in [
            "# not a heading",
            "- not a list",
            "> not a quote",
            "--- not a rule",
            "1. not ordered",
        ] {
            let (text, marks) = inline_marks(line);
            assert_eq!(text, line, "{line:?} must render literally");
            assert!(marks.iter().all(|m| m.is_plain()), "{line:?}");
        }
    }

    #[test]
    fn newlines_are_preserved_rather_than_reflowed() {
        // A multi-line reply (a `/fortune`, say) keeps the breaks the server
        // put in it; a document parser would collapse them into spaces.
        let (text, _) = inline_marks("line one\nline two\n\nline four");
        assert_eq!(text, "line one\nline two\n\nline four");
    }

    #[test]
    fn a_block_looking_line_does_not_spoil_its_neighbours() {
        let (text, marks) = inline_marks("**yes**\n# no\n**yes**");
        assert_eq!(text, "yes\n# no\nyes");
        assert!(marks[0].strong, "the first line still parses");
        assert!(marks[text.find("# no").unwrap()].is_plain());
    }

    #[test]
    fn a_link_marks_its_text_and_drops_the_brackets() {
        let (text, marks) = inline_marks("see [the docs](https://example.com)");
        assert_eq!(text, "see the docs");
        assert!(marks[text.find("the docs").unwrap()].link);
    }

    #[test]
    fn unmatched_markers_stay_literal() {
        // Standard CommonMark behaviour, and what a reader typing an asterisk
        // expects to see.
        let (text, _) = inline_marks("2 * 3 * 4");
        assert_eq!(text, "2 * 3 * 4");
        let (text, _) = inline_marks("a_b_c");
        assert_eq!(text, "a_b_c", "intraword underscores are not emphasis");
    }

    #[test]
    fn every_line_yields_exactly_one_mark_per_character() {
        // The invariant the caller relies on to slice marks alongside wrapped
        // rows. If it ever breaks, styling silently lands on the wrong glyphs.
        for input in [
            "plain",
            "**bold**",
            "# heading-ish",
            "a\nb\nc",
            "mixed **bold** and `code`",
            "",
            "\n\n",
            "émile **café**",
        ] {
            let (text, marks) = inline_marks(input);
            assert_eq!(
                marks.len(),
                text.chars().count(),
                "{input:?} produced {} marks for {} chars",
                marks.len(),
                text.chars().count(),
            );
        }
    }

    #[test]
    fn plain_text_renders_verbatim() {
        let lines = render_markdown("hello world", &Theme::dark());
        let text = flat_text(&lines);
        assert!(text.contains("hello world"));
    }

    #[test]
    fn heading_gets_prefix() {
        let lines = render_markdown("## title", &Theme::dark());
        let text = flat_text(&lines);
        assert!(text.contains("## title"));
    }

    #[test]
    fn bold_runs_apply_bold_modifier() {
        let lines = render_markdown("hello **world**", &Theme::dark());
        let has_bold = lines.iter().any(|l| {
            l.spans.iter().any(|s| {
                s.style.add_modifier.contains(Modifier::BOLD) && s.content.contains("world")
            })
        });
        assert!(has_bold);
    }

    #[test]
    fn italic_runs_apply_italic_modifier() {
        let lines = render_markdown("hello *world*", &Theme::dark());
        let has_italic = lines.iter().any(|l| {
            l.spans.iter().any(|s| {
                s.style.add_modifier.contains(Modifier::ITALIC) && s.content.contains("world")
            })
        });
        assert!(has_italic);
    }

    #[test]
    fn strikethrough_runs_apply_crossed_out_modifier() {
        let lines = render_markdown("a ~~gone~~ word", &Theme::dark());
        assert_eq!(flat_text(&lines).trim(), "a gone word");
        let struck = lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .find(|s| s.content.contains("gone"))
            .unwrap();
        assert!(struck.style.add_modifier.contains(Modifier::CROSSED_OUT));
    }

    #[test]
    fn code_span_renders_with_backticks() {
        let lines = render_markdown("see `foo` here", &Theme::dark());
        let text = flat_text(&lines);
        assert!(text.contains("`foo`"));
    }

    #[test]
    fn unordered_list_renders_bullets() {
        let lines = render_markdown("- a\n- b\n- c", &Theme::dark());
        let text = flat_text(&lines);
        assert!(text.contains("• a"));
        assert!(text.contains("• b"));
        assert!(text.contains("• c"));
    }

    #[test]
    fn blockquote_prefix_appears() {
        let lines = render_markdown("> quoted text", &Theme::dark());
        let text = flat_text(&lines);
        assert!(text.contains("│ quoted text"));
    }

    #[test]
    fn at_mention_is_highlighted() {
        let lines = render_markdown("hi @alice and @bob_42", &Theme::dark());
        let mentions: Vec<&str> = lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .filter(|s| s.content.starts_with('@'))
            .map(|s| s.content.as_ref())
            .collect();
        assert!(mentions.contains(&"@alice"));
        assert!(mentions.contains(&"@bob_42"));
    }

    #[test]
    fn lone_at_sign_is_not_a_mention() {
        let lines = render_markdown("email me at me", &Theme::dark());
        let mentions = lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .filter(|s| s.content.starts_with('@') && s.style.add_modifier.contains(Modifier::BOLD))
            .count();
        assert_eq!(mentions, 0);
    }

    #[test]
    fn horizontal_rule_renders_dashes() {
        let lines = render_markdown("above\n\n---\n\nbelow", &Theme::dark());
        let text = flat_text(&lines);
        assert!(text.contains("───"));
    }

    #[test]
    fn image_placeholder_carries_alt_text_and_url_when_shown() {
        // Default (Show): the alt rides the tag and the URL is surfaced so the
        // terminal can make it clickable (replies/journal, which draw no graphics).
        let lines = render_markdown("![a cat](https://x/cat.png)", &Theme::dark());
        let text = flat_text(&lines);
        assert!(
            text.contains("[image: a cat]"),
            "alt is in the tag: {text:?}"
        );
        assert!(
            text.contains("https://x/cat.png"),
            "url is surfaced as text: {text:?}"
        );
    }

    #[test]
    fn image_url_is_hidden_when_image_is_drawn_as_graphics() {
        // The post body draws the image itself, so the long URL is suppressed.
        let lines = render_markdown_with(
            "![a cat](https://x/cat.png)",
            &Theme::dark(),
            ImageUrls::Hide,
        );
        let text = flat_text(&lines);
        assert!(
            text.contains("[image: a cat]"),
            "alt is in the tag: {text:?}"
        );
        assert!(
            !text.contains("https://x/cat.png"),
            "url not inlined: {text:?}"
        );
    }

    #[test]
    fn image_without_alt_is_a_plain_tag() {
        let lines = render_markdown_with("![](https://x/cat.png)", &Theme::dark(), ImageUrls::Hide);
        let text = flat_text(&lines);
        assert!(
            text.contains("[image]"),
            "no-alt image is a plain tag: {text:?}"
        );
        assert!(!text.contains("[image:"), "no empty alt suffix");
    }

    #[test]
    fn link_surfaces_its_url_on_its_own_line() {
        let lines = render_markdown("see [the site](https://x.example/page)", &Theme::dark());
        let text = flat_text(&lines);
        assert!(text.contains("the site"), "link text shown: {text:?}");
        // The URL is surfaced bare (no parens) on its own line below the text, so
        // it can't wrap mid-string and the terminal can linkify the whole thing.
        assert!(
            text.lines().any(|l| l.trim() == "https://x.example/page"),
            "url is alone on its own line: {text:?}"
        );
        assert!(
            !text.contains("(https://x.example/page)"),
            "url is no longer parenthesised inline: {text:?}"
        );
    }

    #[test]
    fn autolink_does_not_duplicate_the_url() {
        // The visible text already IS the URL — don't render `url (url)`.
        let lines = render_markdown("<https://x.example/page>", &Theme::dark());
        let text = flat_text(&lines);
        assert!(
            text.contains("https://x.example/page"),
            "url shown: {text:?}"
        );
        assert_eq!(
            text.matches("https://x.example/page").count(),
            1,
            "url appears exactly once: {text:?}"
        );
    }

    #[test]
    fn email_autolink_does_not_duplicate_with_mailto() {
        // `<a@b>` => visible text "a@b", dest_url "mailto:a@b" — the suffix would
        // read `a@b (mailto:a@b)`; the mailto-aware dedup suppresses it.
        let lines = render_markdown("<user@example.com>", &Theme::dark());
        let text = flat_text(&lines);
        assert!(text.contains("user@example.com"), "address shown: {text:?}");
        assert!(
            !text.contains("mailto:"),
            "no redundant mailto suffix: {text:?}"
        );
    }

    #[test]
    fn link_with_inline_code_matching_url_is_not_duplicated() {
        // `[`url`](url)`: the code content IS the URL, so the visible text already
        // conveys it — the suffix must be suppressed (code is accumulated to the
        // dedup string).
        let lines = render_markdown(
            "[`https://x.example/p`](https://x.example/p)",
            &Theme::dark(),
        );
        let text = flat_text(&lines);
        assert_eq!(
            text.matches("https://x.example/p").count(),
            1,
            "code-as-url link not duplicated: {text:?}"
        );
    }

    #[test]
    fn link_with_inline_code_and_distinct_url_still_surfaces_url() {
        // Mixed link text including code, distinct from the URL — surface the URL.
        let lines = render_markdown("[run `cmd` now](https://x.example/p)", &Theme::dark());
        let text = flat_text(&lines);
        assert!(text.contains("run "), "text shown: {text:?}");
        assert!(text.contains("`cmd`"), "code shown: {text:?}");
        assert!(
            text.lines().any(|l| l.trim() == "https://x.example/p"),
            "distinct url surfaced on its own line: {text:?}"
        );
    }

    #[test]
    fn content_preview_drops_images_and_collapses_whitespace() {
        let p = content_preview("![alt](https://x/a.png)\n\nThe knight took her hand.", 200);
        assert_eq!(p, "The knight took her hand.");
    }

    #[test]
    fn content_preview_is_empty_for_image_only_post() {
        // The list item flags the image (via images::has_image); the preview
        // text itself is empty.
        assert_eq!(content_preview("![alt](https://x/a.png)", 200), "");
    }

    #[test]
    fn content_preview_truncates() {
        let p = content_preview(&"x ".repeat(200), 10);
        assert!(p.chars().count() <= 10);
        assert!(p.ends_with('…'));
    }

    #[test]
    fn empty_input_yields_empty_output() {
        let lines = render_markdown("", &Theme::dark());
        assert!(lines.is_empty() || lines.iter().all(|l| l.spans.is_empty()));
    }

    #[test]
    fn multiparagraph_keeps_separation() {
        let lines = render_markdown("first para\n\nsecond para", &Theme::dark());
        let text = flat_text(&lines);
        assert!(text.contains("first para"));
        assert!(text.contains("second para"));
    }

    #[test]
    fn a_code_block_keeps_its_lines() {
        let theme = Theme::cyber();
        let lines = render_markdown("```\none\n\n  two @x\n```\nafter", &theme);
        assert_eq!(flat_text(&lines), "one\n\n  two @x\n\nafter\n");
        let quoted = render_markdown("> ```\n> one\n> two\n> ```", &theme);
        assert_eq!(flat_text(&quoted), "│ one\n│ two\n");
    }

    #[test]
    fn html_reads_as_it_was_typed() {
        let theme = Theme::cyber();
        let lines = render_markdown("a <b>bold</b> claim", &theme);
        assert_eq!(flat_text(&lines), "a <b>bold</b> claim\n");
        let lines = render_markdown("<div>\nhidden?\n</div>", &theme);
        assert_eq!(flat_text(&lines).trim_end(), "<div>\nhidden?\n</div>");
        assert_eq!(
            content_preview("<div>hidden?</div>", 80),
            "<div>hidden?</div>"
        );
    }

    #[test]
    fn a_numbered_list_keeps_its_numbers() {
        let theme = Theme::cyber();
        let lines = render_markdown("3. c\n4. d\n   - x\n   - y\n5. e", &theme);
        assert_eq!(flat_text(&lines), "3. c\n4. d\n  • x\n  • y\n5. e");
    }

    #[test]
    fn a_preview_does_not_run_blocks_together() {
        assert_eq!(
            content_preview("# Title\nbody\n- a\n- b", 80),
            "Title body a b"
        );
    }

    #[test]
    fn a_chat_link_shows_where_it_goes_when_its_label_says_otherwise() {
        let (text, marks) = inline_marks("[https://bank.example](https://evil.example) hi");
        assert_eq!(text, "https://bank.example (https://evil.example) hi");
        assert_eq!(marks.len(), text.chars().count());
        for same in ["[docs](https://x.example)", "<https://x.example>"] {
            assert!(!inline_marks(same).0.contains('('), "{same}");
        }
    }
}
