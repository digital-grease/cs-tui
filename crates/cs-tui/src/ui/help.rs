//! `?`-triggered help overlay: a centered, scrollable modal listing global
//! navigation, the keys shared across the list and reading screens, and the
//! per-screen actions that don't fit in a one-line status bar.
//!
//! The body is taller than a short terminal, so it scrolls (`j`/`k`, arrows,
//! PgUp/PgDn, `g`/`G`) and shows how much is left, instead of silently clipping
//! the groups at the bottom. Every other key still closes it, so the old "press
//! any key to dismiss" reflex keeps working.
use std::cell::Cell;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Frame;

use super::theme::Theme;

/// A single `key → description` row in the help body. An empty `keys` makes the
/// row a note: it lines up under the descriptions with no key beside it.
struct Row {
    keys: &'static str,
    desc: &'static str,
}

/// Card width in columns, clamped to the terminal on narrow screens.
const CARD_WIDTH: u16 = 64;

/// Columns the key column occupies, including its two-space indent. Wrapped
/// description rows are indented to the same place.
const KEY_COL: usize = 14;

/// The tab-bar sections. They carry no key of their own: the arrows cycle them,
/// which is what the Global group says.
const SECTIONS: &[Row] = &[
    Row {
        keys: "← / →",
        desc: "Feed · Notifications · C-Mail · cIRC · Bookmarks · Topics · Profile · Journal · Guilds · Programs · Settings",
    },
];

const GLOBAL: &[Row] = &[
    Row {
        keys: "Esc",
        desc: "back, or the menu on a top-level section",
    },
    Row {
        keys: "Backspace",
        desc: "back",
    },
    Row {
        keys: "← / →",
        desc: "cycle sections. There are no number keys: an eleventh section left the digits a key short, so they now reach the screen underneath instead",
    },
    Row {
        keys: "Tab / Shift+Tab",
        desc: "switch sub-tabs (profile, guild)",
    },
    Row {
        keys: "mouse",
        desc: "drag to select/copy · ctrl/⌘-click opens links (run --mouse for wheel scroll)",
    },
    Row {
        keys: "i",
        desc: "toggle inline images (turn off to recover if a post renders as garbage)",
    },
    Row {
        keys: "Ctrl+F",
        desc: "search users, posts, and replies",
    },
    Row {
        keys: "?",
        desc: "this help",
    },
    Row {
        keys: "Ctrl+C",
        desc: "quit",
    },
];

const COMMON: &[Row] = &[
    Row {
        keys: "j / ↓",
        desc: "move down",
    },
    Row {
        keys: "k / ↑",
        desc: "move up",
    },
    Row {
        keys: "g / Home",
        desc: "jump to top",
    },
    Row {
        keys: "G / End",
        desc: "jump to bottom",
    },
    Row {
        keys: "n",
        desc: "fetch the next page of results",
    },
    Row {
        keys: "PgUp / PgDn",
        desc: "page through the list a screenful at a time (PgDn at the end fetches the next page)",
    },
    Row {
        keys: "Enter",
        desc: "open / select",
    },
    Row {
        keys: "r",
        desc: "refresh",
    },
    Row {
        keys: "c",
        desc: "compose / new",
    },
    Row {
        keys: "b",
        desc: "bookmark (feed / post)",
    },
    Row {
        keys: "w",
        desc: "watch / unwatch thread (post detail)",
    },
    Row {
        keys: "J / K",
        desc: "scroll the text of a long note (journal)",
    },
    Row {
        keys: "/",
        desc: "search (topics)",
    },
];

const POSTS: &[Row] = &[
    Row {
        keys: "J/K or ↑/↓",
        desc: "select the next / previous reply on post detail. The arrows scroll the post body first and start selecting once you reach the replies; J goes straight there, j / k always scroll a line",
    },
    Row {
        keys: "e",
        desc: "edit your own entry (on post detail, the selected reply)",
    },
    Row {
        keys: "F",
        desc: "flag an entry or reply for review, with an optional reason",
    },
    Row {
        keys: "v",
        desc: "show / hide a post behind its content warning (post detail)",
    },
    Row {
        keys: "a",
        desc: "attend an event, or stop attending it (post detail). Attending closes when the event ends, or when it starts if it has no end",
    },
    Row {
        keys: "A",
        desc: "show who is going to an event; press again for more, and once everyone is listed to hide the list (post detail)",
    },
    Row {
        keys: "",
        desc: "the server allows an edit for 5 minutes after posting, on supporter accounts",
    },
    Row {
        keys: "",
        desc: "a post whose author turned replies off shows \"replies off\", and R and Q say so instead of opening the editor",
    },
];

const PROFILE: &[Row] = &[
    Row {
        keys: "F",
        desc: "follow / unfollow (someone else's profile)",
    },
    Row {
        keys: "m",
        desc: "start a C-Mail conversation with them",
    },
    Row {
        keys: "P",
        desc: "poke them (someone else's profile)",
    },
    Row {
        keys: "e",
        desc: "edit your own profile",
    },
    Row {
        keys: "E",
        desc: "edit the selected post (your own Posts tab)",
    },
    Row {
        keys: "P",
        desc: "pin / unpin the selected post (your own Posts tab)",
    },
    Row {
        keys: "",
        desc: "the guilds tab lists every guild they are in, the one on their profile badge first, then their apprenticeships; Enter opens one",
    },
];

const GUILDS: &[Row] = &[
    Row {
        keys: "J then y",
        desc: "join the guild you are looking at",
    },
    Row {
        keys: "",
        desc: "the server picks the role: your badge guild if you have none yet, otherwise an apprenticeship, and you can hold five of those",
    },
    Row {
        keys: "P then y",
        desc: "make this guild the badge on your profile; the guild it replaces becomes an apprenticeship, so you stay in both",
    },
    Row {
        keys: "L then y",
        desc: "leave (an apprenticeship too); founders cannot leave through the API",
    },
    Row {
        keys: "",
        desc: "join, promote and leave each ask before sending, and each is a 3/min, 15/day write, so a mistyped key costs nothing; any key but y cancels",
    },
    Row {
        keys: "c",
        desc: "start a thread; guild forums are open, so membership is not required",
    },
];

const PROGRAMS: &[Row] = &[
    Row {
        keys: "Enter",
        desc: "read the selected program's source. cs-tui cannot run a program — web ones belong to the website terminal, term and wasm to the terminal machine — so reading it and saving it is what it offers",
    },
    Row {
        keys: "m",
        desc: "switch between the public gallery and your own programs (drafts and recalled ones included)",
    },
    Row {
        keys: "t",
        desc: "cycle the runtime filter: all / web / term / wasm",
    },
    Row {
        keys: "P",
        desc: "publish a program from a local file. Publishing an existing name releases the next version; unchanged source is a no-op",
    },
    Row {
        keys: "d",
        desc: "recall your program — it leaves the gallery, its release history stays, and publishing again resumes from the next version. Only in your own listing (`m`); the public gallery is other people's",
    },
    Row {
        keys: "D",
        desc: "delete the record instead, which is what frees the slot it holds against your program count. Irreversible, and refused on a program a moderator took down",
    },
    Row {
        keys: ", / .",
        desc: "walk the release history while reading source. Releases are immutable, so an old version is exactly what went out. (Not `[` / `]` — those are the jukebox volume, globally)",
    },
    Row {
        keys: "w",
        desc: "write the open source to a file (a wasm binary is decoded first). It will not overwrite an existing file",
    },
    Row {
        keys: "publish form",
        desc: "Tab / Shift+Tab move between fields, Space cycles the runtime, Enter or Ctrl+D publishes, Esc cancels. The source comes from a file: a program is something you wrote in an editor, and a wasm binary cannot be typed",
    },
    Row {
        keys: "save prompt",
        desc: "Enter writes the file, Esc cancels. Both it and the publish form capture every printable key, so `?` cannot be opened from inside them — their keys are on the status bar",
    },
];

/// The line-break key, which cIRC and C-Mail share (see
/// [`super::composer::is_newline_key`]).
const NEW_LINE: &str = "while typing a message, start a new line; a message holds up to 10 lines. Ctrl+J does the same where Alt+Enter is taken (Windows Terminal, WezTerm, macOS unless Option is set to Meta), and on Windows so do Ctrl+Enter and Shift+Enter";

const CIRC: &[Row] = &[
    Row {
        keys: "",
        desc: "the composer always has focus, so every letter you type joins the message and the room's own actions are chords",
    },
    Row {
        keys: "Enter",
        desc: "send",
    },
    Row {
        keys: "Alt+Enter",
        desc: NEW_LINE,
    },
    Row {
        keys: "Ctrl+E",
        desc: "expand the draft into the built-in editor",
    },
    Row {
        keys: "Ctrl+R",
        desc: "retry sends that failed",
    },
    Row {
        keys: "Ctrl+U",
        desc: "show / hide the room roster (who is in the room)",
    },
    Row {
        keys: "Ctrl+A",
        desc: "actions for the message under the cursor (below). The composer is always live, so this is the only key in a room that is not typed",
    },
    Row {
        keys: "↑ / ↓",
        desc: "move through the room history (PgUp/PgDn too)",
    },
    Row {
        keys: "← / →",
        desc: "move the caret through the draft; it wraps onto more rows as the message grows",
    },
    Row {
        keys: "Home / End",
        desc: "jump the caret to the start / end of the draft",
    },
    Row {
        keys: "",
        desc: "your presence is published while a room is open, so everyone sees you in its user list; set circ_presence = false in config.toml to stay invisible",
    },
    Row {
        keys: "",
        desc: "a message that @-mentions you is marked with an @ beside the speaker's name, and your handle is picked out in the text",
    },
];

const CIRC_SELECT: &[Row] = &[
    Row {
        keys: "j / k",
        desc: "pick a message",
    },
    Row {
        keys: "Home / End",
        desc: "jump to the oldest / newest message held",
    },
    Row {
        keys: "d then y",
        desc: "delete your own message (it can't be undone)",
    },
    Row {
        keys: "F",
        desc: "flag the message for review, with an optional reason",
    },
    Row {
        keys: "o",
        desc: "open the image or GIF, or play the track",
    },
    Row {
        keys: "v",
        desc: "reveal a spoiler, or the original of a rewritten message; again to undo it",
    },
    Row {
        keys: "m",
        desc: "mute the author in this room",
    },
    Row {
        keys: "y",
        desc: "copy the message",
    },
    Row {
        keys: "p",
        desc: "open the author's profile",
    },
    Row {
        keys: "c",
        desc: "start a C-Mail conversation with the author",
    },
    Row {
        keys: "Esc",
        desc: "close the menu, back to the composer",
    },
];

const CMAIL: &[Row] = &[
    Row {
        keys: "Alt+Enter",
        desc: NEW_LINE,
    },
    Row {
        keys: "d then y",
        desc: "delete your own message, with the composer unfocused (it can't be undone; it stays as a deleted marker for both of you)",
    },
    Row {
        keys: "o",
        desc: "open the image or GIF, or play the track",
    },
    Row {
        keys: "v",
        desc: "reveal a spoiler, or the original of a rewritten message; again to undo it",
    },
    Row {
        keys: "",
        desc: "your typing is published while a conversation is open, so the other person sees \"is typing\"; set cmail_typing = false in config.toml to stop that",
    },
];

const JUKEBOX: &[Row] = &[
    Row {
        keys: "p",
        desc: "play / pause the focused jukebox track",
    },
    Row {
        keys: "o",
        desc: "open the attachment: a picture full screen when your terminal can draw it (any key closes), otherwise in your browser",
    },
    Row {
        keys: "s",
        desc: "stop playback (also turns shuffle off)",
    },
    Row {
        keys: "S",
        desc: "shuffle: play random jukebox posts (press while idle to start). Set shuffle_genre in config.toml to keep it to one genre",
    },
    Row {
        keys: "< / >",
        desc: "previous / next track (next is a random pick at the newest)",
    },
    Row {
        keys: "[ / ]",
        desc: "volume down / up (playback needs mpv, and yt-dlp for YouTube)",
    },
];

const EDITOR: &[Row] = &[
    Row {
        keys: "type / Enter",
        desc: "write the post/reply/note body (built-in editor, no $EDITOR needed)",
    },
    Row {
        keys: "↑↓←→",
        desc: "move the cursor · lines soft-wrap · PgUp/PgDn page",
    },
    Row {
        keys: "Ctrl+D",
        desc: "save the body and continue to the post options",
    },
    Row {
        keys: "track",
        desc: "a post or reply may carry one jukebox track, typed on the options screen as `youtube url | artist | title | genre` — the same shape as /song in chat, except that a post needs all four parts. Clearing the field on an edit removes the track. Images are uploaded on the website and go inline in the body as markdown",
    },
    Row {
        keys: "event",
        desc: "a post or guild thread may carry one event: type its title on the options screen and its start, end, place and link appear. Times are YYYY-MM-DD HH:MM in your configured timezone, or add an offset (2026-12-24 19:00 -05:00); an end can be just HH:MM. Clearing the title on an edit removes the event, and attendees are told",
    },
    Row {
        keys: "no replies",
        desc: "a new post can turn replies off for everyone, you included. It can't be changed after posting",
    },
    Row {
        keys: "Esc / Ctrl+C",
        desc: "cancel and discard",
    },
    Row {
        keys: "paste",
        desc: "paste multi-line text directly (set `editor` in config for an external editor)",
    },
];

/// Build the help body, wrapping each description to `desc_width` columns so a
/// long line continues under the key column instead of being cut off. Kept
/// separate from rendering so tests can assert on the content without a
/// terminal backend.
fn help_lines(theme: &Theme, desc_width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let group = |lines: &mut Vec<Line<'static>>, title: &'static str, rows: &[Row]| {
        lines.push(Line::from(Span::styled(title, theme.accent_style())));
        for row in rows {
            for (i, chunk) in super::chat::word_wrap(row.desc, desc_width)
                .into_iter()
                .enumerate()
            {
                let keys = if i == 0 {
                    format!("  {:<width$}", row.keys, width = KEY_COL - 2)
                } else {
                    " ".repeat(KEY_COL)
                };
                lines.push(Line::from(vec![
                    Span::styled(keys, theme.base()),
                    Span::styled(chunk, theme.muted_style()),
                ]));
            }
        }
        lines.push(Line::from(""));
    };

    group(&mut lines, "Sections", SECTIONS);
    group(&mut lines, "Global", GLOBAL);
    group(&mut lines, "Lists & reading", COMMON);
    group(&mut lines, "Posts & replies", POSTS);
    group(&mut lines, "Profile", PROFILE);
    group(&mut lines, "Guilds", GUILDS);
    group(&mut lines, "Programs", PROGRAMS);
    group(&mut lines, "cIRC room", CIRC);
    group(&mut lines, "cIRC message actions (Ctrl+A)", CIRC_SELECT);
    group(&mut lines, "C-Mail conversation", CMAIL);
    group(&mut lines, "Editor (compose)", EDITOR);
    group(&mut lines, "Jukebox", JUKEBOX);
    lines.push(Line::from(Span::styled(
        "Each screen shows its own keys in the status bar.",
        theme.muted_style(),
    )));
    lines
}

/// What a key pressed while the help overlay is open means to the shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelpIntent {
    /// The key scrolled the overlay (or did nothing): keep it open.
    None,
    /// Dismiss the overlay and return to the screen underneath.
    Close,
    /// Ctrl+C: quit, the same as everywhere else.
    Quit,
}

/// The `?` help overlay. Holds the scroll offset so the body can be longer than
/// the terminal without any of it being unreachable.
#[derive(Debug, Default)]
pub struct HelpOverlay {
    /// First body row drawn, counted in wrapped rows from the top.
    scroll: u16,
    /// Max scroll offset for the last rendered size, recomputed each render (the
    /// content height depends on the card width, and the viewport on the
    /// terminal). Key handling clamps to it so scrolling stops at the last row.
    max_scroll: Cell<u16>,
    /// Body rows visible in the last render, so PgUp/PgDn move a real page.
    page: Cell<u16>,
}

impl HelpOverlay {
    /// A fresh overlay, scrolled to the top.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Route a key while the overlay is open. Scroll keys move the body and keep
    /// it open; anything else closes it, which preserves the long-standing
    /// "press any key to dismiss" behavior.
    pub fn handle_key(&mut self, key: KeyEvent) -> HelpIntent {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return HelpIntent::Quit;
        }
        let max = self.max_scroll.get();
        let page = self.page.get().max(1);
        // A resize can leave the offset past the end; fold that in first so a
        // single `k` moves visibly rather than unwinding a stale offset.
        self.scroll = self.scroll.min(max);
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => {
                self.scroll = self.scroll.saturating_add(1).min(max);
            }
            KeyCode::Char('k') | KeyCode::Up => self.scroll = self.scroll.saturating_sub(1),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_add(page).min(max),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(page),
            KeyCode::Char('g') | KeyCode::Home => self.scroll = 0,
            KeyCode::Char('G') | KeyCode::End => self.scroll = max,
            _ => return HelpIntent::Close,
        }
        HelpIntent::None
    }

    /// Render the help overlay centered over `area`.
    /// Where [`Self::render`] draws the card inside `area`, or `None` when
    /// there is no room for one. Exposed so the shell knows which cells an
    /// overlay covered.
    #[must_use]
    pub fn card(&self, area: Rect, theme: &Theme) -> Option<Rect> {
        self.layout(area, theme).map(|(card, _)| card)
    }

    /// The card and the lines it holds, computed once for both [`Self::card`]
    /// and [`Self::render`] so the two cannot disagree.
    fn layout(&self, area: Rect, theme: &Theme) -> Option<(Rect, Vec<Line<'static>>)> {
        let w = CARD_WIDTH.min(area.width.saturating_sub(2));
        if w == 0 || area.height == 0 {
            return None; // no room for a card at all
        }
        let desc_width = (w as usize).saturating_sub(2 + KEY_COL).max(8);
        let lines = help_lines(theme, desc_width);
        // Borders (2) plus the hint row (1).
        let h = (lines.len() as u16).saturating_add(3).min(area.height);
        let x = area.x + area.width.saturating_sub(w) / 2;
        let y = area.y + area.height.saturating_sub(h) / 2;
        Some((Rect::new(x, y, w, h), lines))
    }

    pub fn render(&self, frame: &mut Frame<'_>, area: Rect, theme: &Theme) {
        let Some((card, lines)) = self.layout(area, theme) else {
            return;
        };

        // Clear the underlying content, then repaint the card in the theme's own
        // background: `Clear` alone leaves the terminal default showing through,
        // which reads as a different opacity on most themes.
        frame.render_widget(Clear, card);
        frame.render_widget(Block::default().style(theme.base()), card);
        let block = Block::default()
            .borders(Borders::ALL)
            .style(theme.base())
            .border_style(theme.accent_style())
            .title(Span::styled(" help ", theme.heading_style()));
        let inner = block.inner(card);
        frame.render_widget(block, card);

        // Reserve the last inner row for the position + keys hint, but only when
        // there's more than one row to share.
        let show_hint = inner.height > 1;
        let body_h = if show_hint {
            inner.height - 1
        } else {
            inner.height
        };
        let total = lines.len() as u16;
        let max_scroll = total.saturating_sub(body_h);
        self.max_scroll.set(max_scroll);
        self.page.set(body_h);
        let scroll = self.scroll.min(max_scroll);

        let body = Rect::new(inner.x, inner.y, inner.width, body_h);
        frame.render_widget(Paragraph::new(lines).scroll((scroll, 0)), body);

        if show_hint {
            let hint = Rect::new(inner.x, inner.y + body_h, inner.width, 1);
            frame.render_widget(
                Paragraph::new(hint_line(scroll, body_h, total, theme)),
                hint,
            );
        }
    }
}

/// The bottom hint row: where you are in the body (only when some of it is off
/// screen), then the keys that move it.
fn hint_line(scroll: u16, view: u16, total: u16, theme: &Theme) -> Line<'static> {
    let mut spans = Vec::new();
    if total > view {
        spans.push(Span::styled(
            format!("{} ", scroll_position(scroll, view, total)),
            theme.accent_style(),
        ));
    }
    spans.push(Span::styled(
        "j/k scroll · g/G ends · any other key closes",
        theme.muted_style(),
    ));
    Line::from(spans)
}

/// "12-32/95 ▲▼": the visible row range, the total, and arrows for the
/// directions that still have content.
fn scroll_position(scroll: u16, view: u16, total: u16) -> String {
    let first = scroll.saturating_add(1).min(total);
    let last = scroll.saturating_add(view).min(total);
    let arrows = match (scroll > 0, last < total) {
        (true, true) => "▲▼",
        (true, false) => "▲",
        (false, true) => "▼",
        (false, false) => "",
    };
    format!("{first}-{last}/{total} {arrows}")
        .trim_end()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEventKind, KeyEventState};
    use unicode_width::UnicodeWidthStr;

    /// Description width of the default-width card, for content assertions.
    const TEST_DESC_WIDTH: usize = CARD_WIDTH as usize - 2 - KEY_COL;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::empty(),
            kind: KeyEventKind::Press,
            state: KeyEventState::empty(),
        }
    }

    fn body_text(theme: &Theme) -> String {
        help_lines(theme, TEST_DESC_WIDTH)
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn render_to_string(overlay: &HelpOverlay, w: u16, h: u16) -> String {
        let theme = Theme::cyber();
        let backend = ratatui::backend::TestBackend::new(w, h);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|f| {
                let area = f.area();
                overlay.render(f, area, &theme);
            })
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect()
    }

    #[test]
    fn help_lists_sections_global_and_common_keys() {
        let text = body_text(&Theme::cyber());
        assert!(text.contains("Sections"));
        assert!(text.contains("Feed"));
        assert!(text.contains("Esc"));
        assert!(text.contains("Ctrl+C"));
        assert!(text.contains("compose"));
        assert!(text.contains("Jukebox"));
        assert!(text.contains("play / pause the focused jukebox track"));
    }

    #[test]
    fn help_lists_the_per_screen_actions() {
        let text = body_text(&Theme::cyber());
        // Posts & replies.
        assert!(text.contains("edit your own entry"));
        assert!(text.contains("flag an entry or reply for review"));
        // Profile.
        assert!(text.contains("poke them"));
        assert!(text.contains("edit the selected post"));
        // cIRC room and its select mode.
        assert!(text.contains("Ctrl+U"));
        assert!(text.contains("show / hide the room roster"));
        assert!(text.contains("Ctrl+A"));
        assert!(text.contains("d then y"));
        assert!(text.contains("mute the author in this room"));
        // Attachments and spoilers, on both chat screens.
        assert_eq!(text.matches("reveal a spoiler").count(), 2);
        assert_eq!(
            text.matches("open the image or GIF, or play the track")
                .count(),
            2
        );
    }

    #[test]
    fn help_covers_the_guild_membership_keys() {
        let text = body_text(&Theme::cyber());
        assert!(text.contains("Guilds"), "no guild group");
        assert!(text.contains("join the guild"));
        assert!(text.contains("the server picks the role"));
        assert!(
            text.contains("make this guild the badge"),
            "promoting an apprenticeship is undocumented"
        );
        assert!(text.contains("leave (an apprenticeship too)"));
        assert!(text.contains("start a thread"));
        // The profile's own guilds tab is named alongside the profile keys.
        assert!(text.contains("the guilds tab lists every guild"));
    }

    #[test]
    fn help_names_the_config_switches_for_published_activity() {
        let text = body_text(&Theme::cyber());
        assert!(text.contains("circ_presence"), "cIRC presence switch");
        assert!(text.contains("cmail_typing"), "C-Mail typing switch");
    }

    #[test]
    fn long_descriptions_wrap_under_the_key_column() {
        let lines = help_lines(&Theme::cyber(), TEST_DESC_WIDTH);
        // Every row fits the card: key column + wrapped description.
        for line in &lines {
            let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
            assert!(
                UnicodeWidthStr::width(text.as_str()) <= CARD_WIDTH as usize - 2,
                "line overflows the card: {text:?}"
            );
        }
    }

    #[test]
    fn body_is_taller_than_a_short_terminal() {
        // The reason the overlay scrolls at all: it can't be shown at once on a
        // 24-row terminal, and silently clipping it hides whole groups.
        assert!(help_lines(&Theme::cyber(), TEST_DESC_WIDTH).len() > 22);
    }

    #[test]
    fn scroll_position_reports_range_and_direction() {
        assert_eq!(scroll_position(0, 10, 30), "1-10/30 ▼");
        assert_eq!(scroll_position(10, 10, 30), "11-20/30 ▲▼");
        assert_eq!(scroll_position(20, 10, 30), "21-30/30 ▲");
        assert_eq!(scroll_position(0, 30, 30), "1-30/30");
    }

    #[test]
    fn render_draws_help_box() {
        let overlay = HelpOverlay::new();
        let text = render_to_string(&overlay, 80, 40);
        assert!(text.contains("help"), "title");
        assert!(text.contains("Notifications"), "section label");
    }

    #[test]
    fn render_shows_that_there_is_more_below() {
        let overlay = HelpOverlay::new();
        let text = render_to_string(&overlay, 80, 24);
        assert!(text.contains("▼"), "no more-below marker: {text}");
        assert!(text.contains("j/k scroll"), "no scroll hint");
    }

    #[test]
    fn scrolling_to_the_end_reveals_the_last_group() {
        let mut overlay = HelpOverlay::new();
        // The first render records the viewport, which is what G scrolls to.
        let first = render_to_string(&overlay, 80, 24);
        assert!(!first.contains("volume down / up"), "last group already up");
        assert_eq!(
            overlay.handle_key(key(KeyCode::Char('G'))),
            HelpIntent::None
        );
        let last = render_to_string(&overlay, 80, 24);
        assert!(last.contains("volume down / up"), "last group unreachable");
        assert!(!last.contains("Notifications"), "body did not scroll");
        assert!(last.contains("▲"), "no more-above marker");
    }

    #[test]
    fn scroll_keys_move_the_body_and_keep_the_overlay_open() {
        let mut overlay = HelpOverlay::new();
        render_to_string(&overlay, 80, 24);
        assert_eq!(
            overlay.handle_key(key(KeyCode::Char('j'))),
            HelpIntent::None
        );
        assert_eq!(overlay.scroll, 1);
        assert_eq!(overlay.handle_key(key(KeyCode::Down)), HelpIntent::None);
        assert_eq!(overlay.scroll, 2);
        assert_eq!(
            overlay.handle_key(key(KeyCode::Char('k'))),
            HelpIntent::None
        );
        assert_eq!(overlay.scroll, 1);
        assert_eq!(overlay.handle_key(key(KeyCode::Up)), HelpIntent::None);
        assert_eq!(overlay.scroll, 0);
        // Already at the top: k is still a scroll key, not a dismiss.
        assert_eq!(overlay.handle_key(key(KeyCode::Up)), HelpIntent::None);
        assert_eq!(overlay.scroll, 0);
    }

    #[test]
    fn page_keys_move_a_whole_page() {
        let mut overlay = HelpOverlay::new();
        render_to_string(&overlay, 80, 24);
        let page = overlay.page.get();
        assert!(page > 1, "viewport not recorded");
        overlay.handle_key(key(KeyCode::PageDown));
        assert_eq!(overlay.scroll, page);
        overlay.handle_key(key(KeyCode::PageUp));
        assert_eq!(overlay.scroll, 0);
    }

    #[test]
    fn scrolling_stops_at_the_last_row() {
        let mut overlay = HelpOverlay::new();
        render_to_string(&overlay, 80, 24);
        let max = overlay.max_scroll.get();
        assert!(max > 0, "content should overflow a 24-row terminal");
        for _ in 0..(max + 10) {
            overlay.handle_key(key(KeyCode::Char('j')));
        }
        assert_eq!(overlay.scroll, max);
        overlay.handle_key(key(KeyCode::Char('g')));
        assert_eq!(overlay.scroll, 0);
    }

    #[test]
    fn any_other_key_closes_and_ctrl_c_quits() {
        let mut overlay = HelpOverlay::new();
        render_to_string(&overlay, 80, 24);
        assert_eq!(overlay.handle_key(key(KeyCode::Esc)), HelpIntent::Close);
        assert_eq!(
            overlay.handle_key(key(KeyCode::Char('?'))),
            HelpIntent::Close
        );
        assert_eq!(overlay.handle_key(key(KeyCode::Enter)), HelpIntent::Close);
        let ctrl_c = KeyEvent {
            code: KeyCode::Char('c'),
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            state: KeyEventState::empty(),
        };
        assert_eq!(overlay.handle_key(ctrl_c), HelpIntent::Quit);
    }

    #[test]
    fn narrow_terminal_still_renders() {
        // The card clamps to the terminal; nothing panics and the body is there.
        let overlay = HelpOverlay::new();
        let text = render_to_string(&overlay, 30, 10);
        assert!(text.contains("help"), "title missing on a narrow terminal");
    }
}
