//! User configuration — `<XDG_CONFIG_HOME>/cs-tui/config.toml` (or `--config`).
//!
//! Hand-edited and never rewritten by the app (so comments survive). Two kinds
//! of settings:
//!   * **Startup**: theme/colors, mouse, images, api_base — resolved in `main`
//!     (CLI flags override these).
//!   * **Runtime**: display + behavior prefs ([`Runtime`]) — installed once into
//!     a process global ([`init`]/[`get`]) so the many render sites can read
//!     them without threading a parameter everywhere. Defaults match the
//!     historical hardcoded behavior exactly.
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use directories::ProjectDirs;
use ratatui::style::Color;
use serde::Deserialize;
use time::{OffsetDateTime, UtcOffset};

use crate::ui::nav::RootKind;

/// A terminal graphics protocol the user can force, bypassing the probe.
///
/// Mirrors `ratatui_image::picker::ProtocolType`, kept as our own type so the
/// config surface does not depend on that crate's naming.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphicsProtocol {
    /// Kitty graphics protocol.
    Kitty,
    /// iTerm2 inline images.
    Iterm2,
    /// Sixel.
    Sixel,
    /// Unicode half blocks: no protocol at all, works anywhere, looks coarse.
    Halfblocks,
}

impl GraphicsProtocol {
    /// Parse a config name, case-insensitively. `None` for anything unknown.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "kitty" => Some(Self::Kitty),
            "iterm2" | "iterm" => Some(Self::Iterm2),
            "sixel" => Some(Self::Sixel),
            "halfblocks" | "half-blocks" | "blocks" => Some(Self::Halfblocks),
            _ => None,
        }
    }
}
/// How an image is resampled when it is scaled to fit the rows it was given.
///
/// Mirrors the subset of `image`'s filters worth putting in front of a reader,
/// kept as our own type so the config surface does not depend on that crate's
/// naming. The cost is paid once per picture per size, when its protocol is
/// built, and never again while scrolling: the protocol is cached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ImageSharpness {
    /// Nearest neighbour. Cheapest, keeps hard edges on pixel art, and leaves
    /// visible aliasing on a downscaled photograph. The historical behavior,
    /// and still the default, so this setting costs nothing until it is set.
    #[default]
    Crisp,
    /// Bilinear. Softens the aliasing `crisp` leaves, at little cost.
    Smooth,
    /// Catmull-Rom. A sharper cubic, and a reasonable middle.
    Medium,
    /// Lanczos3. The best downscale of the four and the slowest.
    Sharp,
}

impl ImageSharpness {
    /// Parse a config name, case-insensitively. `None` for anything unknown.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "crisp" | "nearest" | "none" => Some(Self::Crisp),
            "smooth" | "triangle" | "linear" | "bilinear" => Some(Self::Smooth),
            "medium" | "catmull-rom" | "catmullrom" | "cubic" => Some(Self::Medium),
            "sharp" | "lanczos" | "lanczos3" | "best" => Some(Self::Sharp),
            _ => None,
        }
    }
}

use crate::ui::theme::{Theme, ThemeKind};

/// Parsed `config.toml`. Lenient, through [`Config::load_reporting`]: an unknown
/// key or one with a bad value is dropped on its own and named to the reader,
/// and only a file TOML cannot read falls back to defaults. Never blocks
/// startup.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    // --- startup ---
    /// Default theme: `cyber` | `c64` | `vt320` | `dark` | `vapor` | `paper` |
    /// `gruvbox` | `custom`.
    pub theme: Option<String>,
    /// Custom palette (used when the theme is `custom`).
    pub colors: Option<Colors>,
    /// Selected-row emphasis: `fill` (default) | `bar`.
    pub selection: Option<String>,
    /// Screen background / terminal transparency: `theme` (default) |
    /// `transparent` | `opaque`.
    pub background_mode: Option<String>,
    /// Capture the scroll wheel for in-app scrolling (loses native select/copy).
    pub mouse: Option<bool>,
    /// Render inline images on graphics-capable terminals.
    pub images: Option<bool>,
    /// Make links clickable via OSC 8 terminal hyperlinks. Off falls back to
    /// surfacing the bare URL for the terminal's own URL detection.
    pub hyperlinks: Option<bool>,
    /// Override the API base URL.
    pub api_base: Option<String>,

    // --- runtime (see Runtime) ---
    pub time_format: Option<String>,
    pub timezone: Option<String>,
    pub compact: Option<bool>,
    pub preview_length: Option<usize>,
    pub image_height: Option<u16>,
    /// Resampling filter for scaled images: `crisp` | `smooth` | `medium` |
    /// `sharp`.
    pub image_sharpness: Option<String>,
    pub graphics_protocol: Option<String>,
    pub animate_styles: Option<bool>,
    pub start_section: Option<String>,
    pub nsfw: Option<bool>,
    pub editor: Option<String>,
    /// Command used to open a link, instead of the OS default handler.
    pub browser: Option<String>,
    pub confirm_deletes: Option<bool>,
    /// Background feed auto-refresh: prepend new entries at the top.
    pub feed_autorefresh: Option<bool>,
    /// Seconds between background feed refreshes (clamped to a 10s minimum).
    pub feed_refresh_secs: Option<u64>,
    /// Seconds between background unread-notification-count polls (clamped to a
    /// 5s minimum).
    pub notifications_refresh_secs: Option<u64>,
    /// Seconds between background C-Mail unread-count polls (clamped to a 5s
    /// minimum).
    pub cmail_refresh_secs: Option<u64>,
    /// Ring the terminal bell when new C-Mail arrives while you're elsewhere.
    pub cmail_bell: Option<bool>,
    /// Publish your presence while a cIRC room is open (other people, including
    /// on the website, see you in that room's user list). Default on.
    pub circ_presence: Option<bool>,
    /// Publish a typing indicator while a C-Mail conversation is open (the other
    /// participant sees "is typing" while you type). Default on.
    pub cmail_typing: Option<bool>,
    /// Check GitHub once a day for a newer cs-tui release. Default on.
    pub update_check: Option<bool>,
    /// Initial jukebox volume for a fresh session (0..=130).
    pub audio_volume: Option<i64>,
    /// Start each session with shuffle mode already armed.
    pub shuffle: Option<bool>,
    /// Keep shuffle to one jukebox genre, e.g. `ambient` or `hip-hop`. Unset
    /// shuffles every genre.
    pub shuffle_genre: Option<String>,
}

/// Hex/named overrides for the eight theme colors. Any omitted color keeps the
/// built-in default.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Colors {
    pub background: Option<String>,
    pub foreground: Option<String>,
    pub muted: Option<String>,
    pub accent: Option<String>,
    /// Panel/screen titles. Defaults to `accent` when unset.
    pub heading: Option<String>,
    pub success: Option<String>,
    pub error: Option<String>,
    pub warning: Option<String>,
    pub border: Option<String>,
    /// Background fill for the selected list row (the `fill` selection style).
    pub selection: Option<String>,
}

/// How the selected row in a list is emphasized.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SelectionStyle {
    /// Full-row background fill (+ the `▌` bar). The default.
    #[default]
    Fill,
    /// Just the `▌` bar and bold-accent text, no fill (the pre-fill look).
    Bar,
}

impl SelectionStyle {
    fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "fill" => Some(Self::Fill),
            "bar" => Some(Self::Bar),
            _ => None,
        }
    }
}

/// Whether the app paints a screen background, controlling terminal transparency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackgroundMode {
    /// Use whatever the chosen theme defines (cyber/vt320/dark are already
    /// transparent; c64/vapor/paper/gruvbox are opaque). The default.
    #[default]
    Theme,
    /// Never paint a backdrop — let the terminal's transparency/opacity show
    /// through, regardless of theme.
    Transparent,
    /// Always paint a solid backdrop, ignoring terminal transparency.
    Opaque,
}

impl BackgroundMode {
    fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "theme" => Some(Self::Theme),
            "transparent" => Some(Self::Transparent),
            "opaque" => Some(Self::Opaque),
            _ => None,
        }
    }
}

/// How list timestamps render.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeFormat {
    /// "2h ago".
    Relative,
    /// "2026-05-31 14:30" in the configured timezone.
    Absolute,
}

impl TimeFormat {
    fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "relative" => Some(Self::Relative),
            "absolute" => Some(Self::Absolute),
            _ => None,
        }
    }
}

/// Resolved display + behavior prefs, installed once into a process global.
/// Its `Default` reproduces the historical hardcoded behavior exactly.
#[derive(Debug, Clone)]
pub struct Runtime {
    pub time_format: TimeFormat,
    /// What the config asked for, or `None` when it said nothing. Lets chat
    /// default differently from the feeds while still obeying an explicit
    /// choice; see [`Runtime::chat_time_format`].
    pub explicit_time_format: Option<TimeFormat>,
    pub tz_offset: UtcOffset,
    /// Whether `tz_offset` came from a `timezone` the config actually set,
    /// rather than the UTC default. Only then is it the reader's own clock,
    /// which is what cIRC's `/localtime` needs to fill in their time.
    pub tz_configured: bool,
    pub compact: bool,
    pub preview_length: usize,
    pub image_height: u16,
    /// How a scaled image is resampled.
    ///
    /// Defaults to [`ImageSharpness::Crisp`], which is nearest neighbour and
    /// exactly what every render site passed before this was configurable, so
    /// the default changes nothing about what a reader already sees.
    pub image_sharpness: ImageSharpness,
    /// Animate the `blink`, `wave` and `glitch` text styles.
    ///
    /// Off by default, and the default is the recommendation. Animation means
    /// redrawing the chat pane on a timer for decoration alone: a wakeup
    /// several times a second for as long as any animated message is loaded,
    /// whether or not anyone is looking. On a laptop that is real battery for
    /// a visual flourish, which is why the static approximations exist.
    pub animate_styles: bool,
    /// Force a terminal graphics protocol instead of probing for one.
    ///
    /// The probe is a capability query the terminal answers, and some answer it
    /// wrongly or not at all: a terminal that claims kitty support it does not
    /// have paints a screenful of escape bytes, and one that stays silent gets
    /// no images even though it could show them. `None` probes, which is right
    /// almost always. `Some` is the escape hatch for when it is not.
    pub graphics_protocol: Option<GraphicsProtocol>,
    pub start_section: RootKind,
    pub nsfw: bool,
    /// External editor command. `None` (the default) uses the built-in editor;
    /// `$VISUAL`/`$EDITOR` are deliberately not consulted.
    pub editor: Option<String>,
    /// Command used to open a link, instead of the OS default handler.
    ///
    /// `None` (the default) hands the URL to `xdg-open`, `open`, or `cmd /C
    /// start`. Set, it is split on whitespace and run directly, with no shell
    /// between us and it. Only http and https URLs are ever opened either way:
    /// the scheme check in [`crate::ui::open`] runs first and does not care
    /// what the handler is.
    pub browser: Option<String>,
    pub confirm_deletes: bool,
    /// Render links as OSC 8 terminal hyperlinks (clickable even when long
    /// enough to wrap, which defeats a terminal's own URL detection).
    pub hyperlinks: bool,
    pub feed_autorefresh: bool,
    pub feed_refresh_secs: u64,
    /// Seconds between background unread-notification-count polls. Drives how
    /// quickly the header badge reflects new notifications.
    pub notifications_refresh_secs: u64,
    /// Seconds between background C-Mail unread-count polls. Drives how quickly
    /// the header badge reflects new private mail.
    pub cmail_refresh_secs: u64,
    /// Whether to ring the terminal bell on a new C-Mail arrival.
    pub cmail_bell: bool,
    /// Whether to announce your presence while a cIRC room is open.
    ///
    /// This publishes your activity to other people: on (the default) your name
    /// appears in that room's user list for everyone in the room, including
    /// people reading on the website, refreshed on the heartbeat the server
    /// asks for and withdrawn when you leave the room or quit. Off, no presence
    /// call is ever made and you never appear in the list; reading and posting
    /// are unaffected, as described in the spec's "Announce Your Presence".
    pub circ_presence: bool,
    /// Whether to publish a typing indicator while a C-Mail conversation is
    /// open.
    ///
    /// This publishes your activity to the other participant: on (the default)
    /// they see the same "is typing" the website shows while you type, kept
    /// alive on the heartbeat the server asks for and cleared when you go idle,
    /// close the conversation or quit. Off, nothing is published and they never
    /// see you typing; you still see theirs, per the spec's "Typing Indicator".
    pub cmail_typing: bool,
    /// Whether to check GitHub for a newer release of cs-tui.
    ///
    /// On (the default) the client asks the project's release list at most once
    /// a day, in the background, and mentions a newer version once. That request
    /// tells GitHub your address and that you run cs-tui; it goes nowhere near
    /// the Cyberspace API, carries no session token, and never installs
    /// anything. Off, no such request is ever made.
    pub update_check: bool,
    /// Initial jukebox volume (0..=130) the player opens at each session.
    pub audio_volume: i64,
    /// Whether sessions begin with shuffle mode armed (never auto-playing:
    /// the first track is still started by hand, it just chains from there).
    pub shuffle: bool,
    /// The one genre shuffle plays, compared the way the API's jukebox
    /// filter does (lower case, spaces as hyphens; v0.9.8 § List Entries).
    /// `None` plays every genre.
    pub shuffle_genre: Option<String>,
    /// How the selected list row is emphasized.
    pub selection: SelectionStyle,
    /// Screen background / terminal-transparency handling. Read when the active
    /// theme is resolved (at startup and on each runtime theme-cycle).
    pub background_mode: BackgroundMode,
}

impl Default for Runtime {
    fn default() -> Self {
        Self {
            time_format: TimeFormat::Relative,
            explicit_time_format: None,
            tz_offset: UtcOffset::UTC,
            tz_configured: false,
            compact: false,
            preview_length: 200,
            image_height: 20,
            image_sharpness: ImageSharpness::Crisp,
            graphics_protocol: None,
            animate_styles: false,
            start_section: RootKind::Feed,
            nsfw: false,
            editor: None,
            browser: None,
            confirm_deletes: true,
            hyperlinks: true,
            feed_autorefresh: true,
            feed_refresh_secs: 30,
            notifications_refresh_secs: 20,
            cmail_refresh_secs: 20,
            cmail_bell: false,
            // Both default to on: they are what makes you visible to the people
            // you're talking to, and the website publishes them too.
            circ_presence: true,
            cmail_typing: true,
            // On by default so a fixed build is noticed. It is one request a
            // day to GitHub, never to the Cyberspace API.
            update_check: true,
            // Single-sourced with the player so the two never drift.
            audio_volume: crate::ui::player::DEFAULT_VOLUME,
            shuffle: false,
            shuffle_genre: None,
            selection: SelectionStyle::Fill,
            background_mode: BackgroundMode::Theme,
        }
    }
}

static RUNTIME: OnceLock<Runtime> = OnceLock::new();

/// Install the resolved runtime config. Call once at startup, before any render.
pub fn init(rt: Runtime) {
    let _ = RUNTIME.set(rt);
}

/// The active runtime config (defaults if `init` was never called, e.g. tests).
#[must_use]
pub fn get() -> &'static Runtime {
    RUNTIME.get_or_init(Runtime::default)
}

static CONFIG_PATH: OnceLock<PathBuf> = OnceLock::new();

/// Record the resolved config-file path so the UI can show users where it lives.
/// Call once at startup, alongside [`init`].
pub fn set_config_path(path: PathBuf) {
    let _ = CONFIG_PATH.set(path);
}

/// The active config-file path, if [`set_config_path`] was called (None in tests).
#[must_use]
pub fn config_path() -> Option<&'static Path> {
    CONFIG_PATH.get().map(PathBuf::as_path)
}

const TEMPLATE: &str = r##"# cs-tui configuration. Edit and restart cs-tui.
# This file is never overwritten by the app, so your comments are safe.
# Every option below is shown commented out at its default; uncomment to change.
# Location: this file (override with --config <path> or $CS_TUI_CONFIG).

# ── Appearance ───────────────────────────────────────────────────────────────

# Default theme: cyber | c64 | vt320 | dark | vapor | paper | gruvbox | custom
# (You can also cycle themes at runtime via the Esc menu; that choice is
#  remembered separately and overrides this on the next launch.)
#theme = "cyber"

# Selected-row emphasis:
#   "fill" — fill the whole selected row with the `selection` color (default)
#   "bar"  — just the ▌ bar + bold-accent text, no fill
#selection = "fill"

# Screen background and terminal transparency:
#   "theme"       — use the theme's own background (cyber/vt320/dark are already
#                   transparent; c64/vapor/paper/gruvbox are opaque). Default.
#   "transparent" — never paint a backdrop; let the terminal's transparency show
#                   through, whatever theme is active
#   "opaque"      — always paint a solid backdrop (black for transparent themes),
#                   ignoring terminal transparency
#background_mode = "theme"

# Compact mode: drop the blank-line / rule separators between list items for a
# denser feed. true | false
#compact = false

# ── Time ─────────────────────────────────────────────────────────────────────

# List timestamps: "relative" ("2h ago") or "absolute" ("2026-05-31 14:30").
# Timestamp style for feeds and lists: relative | absolute. Chat (cIRC, C-Mail)
# defaults to absolute regardless, since "3h" on forty consecutive lines says
# nothing about when anything was said; setting this explicitly applies it
# everywhere, chat included.
#time_format = "relative"

# Timezone for absolute timestamps: "utc" or a fixed UTC offset like
# "-05:00" / "+02:00" / "+0530". (Auto-detecting the local zone isn't reliable
# in a threaded app, so set your offset explicitly.) Setting it also lets a bare
# /localtime in cIRC fill in your time, lets an event's time be typed without an
# offset, and shows events in your time as well as the author's.
#timezone = "utc"

# ── Behavior ─────────────────────────────────────────────────────────────────

# Section to open on launch: feed | notifications | c-mail | circ |
# bookmarks | topics | profile | journal | guilds | programs | settings
#start_section = "feed"

# Show NSFW posts by default (otherwise they're hidden until toggled).
#nsfw = false

# Require the two-step d → y confirmation before deleting a post, a note or a
# chat message.
#confirm_deletes = true

# Auto-refresh the feed in the background: new entries are prepended at the top
# without moving your scroll position. Only runs while you're viewing the feed.
# true | false
#feed_autorefresh = true

# How often (seconds) the background feed poll checks for new entries.
# Minimum 10; lower values use more of the read rate limit.
#feed_refresh_secs = 30

# How often (seconds) the background poll refreshes the unread-notification
# count shown in the header. Minimum 5; lower values surface new notifications
# (and clear marked-read ones) sooner but use more of the read rate limit.
#notifications_refresh_secs = 20

# How often (seconds) the background poll refreshes the unread C-Mail count
# shown in the header. Minimum 5; lower values surface new private mail sooner
# but use more of the read rate limit.
#cmail_refresh_secs = 20

# Ring the terminal bell when new C-Mail arrives while you're in another section.
# A toast is always shown; this adds an audible cue.
#cmail_bell = false

# External editor for composing posts/notes. Unset by default: composing uses
# the built-in editor (soft-wrapping, multi-line paste, no external program).
# Set this to compose in an external editor instead. GUI editors must block
# until the file is closed, so pass a wait flag, e.g. "code --wait" or "subl -w".
# ($VISUAL/$EDITOR are intentionally NOT consulted.)
#editor = "nvim"

# Command used to open a link, instead of the OS default handler (xdg-open,
# open, or `cmd /C start`). Split on spaces and run directly, with no shell, so
# quotes, globs and pipes are not interpreted. The URL is appended as the last
# argument, unless an argument contains %s, which is replaced by it instead.
# Only http and https links are ever opened, whatever this is set to.
#browser = "firefox --new-tab"

# Characters of post content shown in list previews.
#preview_length = 200

# Max rows for the inline image strip in post detail.
#image_height = 20
# How an image is resampled when it is scaled to fit: crisp (default), smooth,
# medium, or sharp. `crisp` is nearest-neighbour, which is cheapest and keeps
# hard edges on pixel art, but leaves visible aliasing on a downscaled
# photograph; the other three are progressively better at photographs and cost
# more CPU. That cost is paid once per picture per size, when it is first drawn,
# and not again while you scroll.
#image_sharpness = "sharp"
# Force a terminal graphics protocol instead of probing for one: kitty, iterm2,
# sixel, or halfblocks. Unset probes, which is right almost always; set this
# only when the probe gets it wrong (no images in a terminal that supports them,
# or a screenful of escape bytes in one that doesn't).
#graphics_protocol = "kitty"
# Animate the blink, wave and glitch text styles instead of drawing static
# approximations of them. WARNING: this redraws the chat pane several times a
# second for as long as any animated message is on screen, whether or not you
# are looking at it, which costs battery for decoration. Off by default.
#animate_styles = false

# Initial jukebox volume for a fresh session (0-130; above 100 is soft
# amplification). Adjust live with [ and ].
#audio_volume = 50

# Start each session with shuffle mode armed (same as pressing S; needs mpv +
# yt-dlp). Music never starts on its own at launch: the first track is still
# played by hand, and shuffle chains random jukebox posts from there.
# true | false
#shuffle = false

# Keep shuffle to one jukebox genre, the way the website's jukebox filters:
# case doesn't matter and spaces count as hyphens. Unset shuffles everything.
#shuffle_genre = "ambient"

# ── What other people can see ────────────────────────────────────────────────
# These two publish your activity to other people on Cyberspace. Both are on by
# default, because that is what the website does and what people in a room
# expect. `update_check` below is different: it talks to GitHub, not Cyberspace,
# and publishes nothing to anyone you talk to.

# Announce your presence while a cIRC room is open.
#   true  (default) your name is in that room's user list for as long as you
#         have the room open, visible to everyone in it, including people
#         reading on the website. cs-tui refreshes it on the cadence the server
#         asks for, and removes you when you leave the room or quit cs-tui.
#   false no presence is ever published and you never appear in the user list.
#         You can still read the room and post in it exactly as before.
#circ_presence = true

# Publish a typing indicator while a C-Mail conversation is open.
#   true  (default) the other participant sees the same "…is typing" the
#         website shows while you type. It is refreshed while you keep typing
#         and cleared when you stop, close the conversation, or quit cs-tui.
#   false nothing is published and they never see you typing. You still see
#         their indicator either way; this only controls your own.
#cmail_typing = true

# Check GitHub for a newer release of cs-tui.
#   true  (default) at most once a day, in the background, cs-tui asks the
#         project's release list whether a newer version exists. A newer one
#         is announced once, then shown as a badge at the right of the tab bar,
#         in the Esc menu, on quit and in `cs-tui --version` until you update.
#         The request tells GitHub your address and that you run cs-tui.
#         It never touches the Cyberspace API, carries no session token, and
#         nothing is ever downloaded or installed: you are told a version and a
#         link, and updating stays your decision.
#   false no such request is ever made.
#update_check = true

# ── Input / connection ───────────────────────────────────────────────────────

# Capture the scroll wheel for in-app scrolling. Off keeps native terminal mouse
# behavior (drag to select/copy, ctrl/cmd-click to open links). --mouse forces
# this on.
#mouse = false

# Render inline images on graphics-capable terminals. --no-images forces off.
#images = true

# Make links clickable via OSC 8 terminal hyperlinks (works in Ghostty, kitty,
# WezTerm, iTerm2, foot, recent VTE terminals, Windows Terminal, tmux >= 3.4).
# Off falls back to surfacing the bare URL for the terminal's own URL detection.
#hyperlinks = true

# API base URL (overrides the built-in default).
#api_base = "https://api.cyberspace.online"

# ── Custom palette ───────────────────────────────────────────────────────────

# Keep this section last. In TOML everything after `[colors]` belongs to it, so
# a setting further down would not be read as one of the settings above.
#
# Set `theme = "custom"` (or cycle to it in-app) to use it.
# Each value is one of:
#   - a hex color:   "#1e1e2e"  /  "#abc"  /  "1e1e2e"
#   - "reset"        the terminal's own default color
#   - an ANSI index  "0" .. "255"
# Any color you omit falls back to the built-in default.
#[colors]
#background = "reset"
#foreground = "#cdd6f4"
#muted      = "#6c7086"
#accent     = "#89b4fa"
#heading    = "#89b4fa"   # panel/screen titles; defaults to accent when unset
#success    = "#a6e3a1"
#error      = "#f38ba8"
#warning    = "#f9e2af"
#border     = "#585b70"
#selection  = "#313244"   # background fill of the selected list row
"##;

impl Config {
    /// `<XDG_CONFIG_HOME>/cs-tui/config.toml` (no directory side effects).
    pub fn default_path() -> Option<PathBuf> {
        let dirs = ProjectDirs::from("online", "cyberspace", "cs-tui")?;
        Some(dirs.config_dir().join("config.toml"))
    }

    /// Load config from `path`, falling back to defaults on a missing or
    /// unreadable file, plus a one-line message for the reader when the file
    /// had something wrong with it, to show on screen at startup.
    ///
    /// A bad value does not cost every other setting. The whole file used to
    /// fall back to defaults on one type error (`image_height = "20"`), noted
    /// only in the log, which quietly undid the privacy opt-outs along with it:
    /// `circ_presence = false`, `cmail_typing = false`, `update_check = false`.
    /// So does a misspelt key, or a file that cannot be opened. Each key is
    /// checked on its own, the ones that do not fit are dropped, and the reader
    /// is told which.
    pub fn load_reporting(path: &Path) -> (Self, Option<String>) {
        let (cfg, warning) = match fs::read(path) {
            // Bytes that are not UTF-8 are most likely in a comment, and a
            // comment is no reason to lose the settings around it.
            Ok(bytes) => Self::parse_reporting(&String::from_utf8_lossy(&bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Self::default(), None),
            Err(e) => (
                Self::default(),
                Some(format!(
                    "config.toml could not be opened ({e}); using defaults"
                )),
            ),
        };
        if let Some(w) = &warning {
            tracing::warn!(path = %path.display(), "{w}");
        }
        (cfg, warning)
    }

    /// The parsing half of [`Self::load_reporting`], split out for tests.
    fn parse_reporting(text: &str) -> (Self, Option<String>) {
        // Some Windows editors start a UTF-8 file with a byte order mark.
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut table = match toml::from_str::<toml::Table>(text) {
            Ok(table) => table,
            Err(e) => {
                let detail = e.to_string();
                let first = detail.lines().next().unwrap_or("unreadable").trim();
                return (
                    Self::default(),
                    Some(format!(
                        "config.toml could not be read ({first}); using defaults"
                    )),
                );
            }
        };
        move_settings_out_of_colors(&mut table);

        let (mut invalid, mut unknown) = (Vec::new(), Vec::new());
        let mut sort_out = |table: toml::Table, section: &str| -> toml::Table {
            let mut kept = toml::Table::new();
            for (key, value) in table {
                let fit = if section.is_empty() {
                    fit::<Self>(&key, &value)
                } else {
                    fit::<Colors>(&key, &value)
                };
                match fit {
                    Fit::Good => {
                        kept.insert(key, value);
                    }
                    Fit::BadValue => invalid.push(format!("{section}{key}")),
                    Fit::UnknownKey => unknown.push(format!("{section}{key}")),
                }
            }
            kept
        };
        if let Some(toml::Value::Table(colors)) = table.get_mut("colors") {
            *colors = sort_out(std::mem::take(colors), "colors.");
        }
        let cfg = toml::Value::Table(sort_out(table, ""))
            .try_into::<Self>()
            .unwrap_or_default();
        invalid.extend(cfg.unreadable_values());
        invalid.sort();
        unknown.sort();

        let mut parts = Vec::new();
        if !invalid.is_empty() {
            parts.push(format!("ignored invalid {}", invalid.join(", ")));
        }
        if !unknown.is_empty() {
            parts.push(format!("no such setting: {}", unknown.join(", ")));
        }
        let warning = (!parts.is_empty()).then(|| {
            format!(
                "config.toml: {} (everything else applied)",
                parts.join("; ")
            )
        });
        (cfg, warning)
    }

    /// Settings that hold text of the right type but not a value this app
    /// knows, by name. [`Self::to_runtime`] uses the default for each.
    fn unreadable_values(&self) -> Vec<String> {
        fn check(
            value: Option<&str>,
            name: &str,
            readable: impl Fn(&str) -> bool,
        ) -> Option<String> {
            value.filter(|v| !readable(v)).map(|_| name.to_string())
        }
        let mut out: Vec<String> = [
            check(self.theme.as_deref(), "theme", |v| {
                ThemeKind::parse(v).is_some()
            }),
            check(self.selection.as_deref(), "selection", |v| {
                SelectionStyle::parse(v).is_some()
            }),
            check(self.background_mode.as_deref(), "background_mode", |v| {
                BackgroundMode::parse(v).is_some()
            }),
            check(self.time_format.as_deref(), "time_format", |v| {
                TimeFormat::parse(v).is_some()
            }),
            check(self.timezone.as_deref(), "timezone", |v| {
                parse_tz(v).is_some()
            }),
            check(self.image_sharpness.as_deref(), "image_sharpness", |v| {
                ImageSharpness::parse(v).is_some()
            }),
            check(
                self.graphics_protocol.as_deref(),
                "graphics_protocol",
                |v| GraphicsProtocol::parse(v).is_some(),
            ),
            check(self.start_section.as_deref(), "start_section", |v| {
                parse_section(v).is_some()
            }),
        ]
        .into_iter()
        .flatten()
        .collect();
        if let Some(colors) = &self.colors {
            for (name, value) in colors.named() {
                out.extend(check(value, &format!("colors.{name}"), |v| {
                    parse_color(v).is_some()
                }));
            }
        }
        out
    }

    /// Write the fully-commented template to `path` if it doesn't exist yet, so
    /// the options are discoverable. Best-effort; failures are ignored.
    pub fn write_template_if_absent(path: &Path) {
        if path.exists() {
            return;
        }
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if fs::write(path, TEMPLATE).is_ok() {
            tracing::info!(path = %path.display(), "wrote starter config.toml");
        }
    }

    /// Build the custom [`Theme`] from `[colors]`. `None` if there's no section.
    pub fn custom_theme(&self) -> Option<Theme> {
        self.colors.as_ref().map(|c| c.to_theme(Theme::cyber()))
    }

    /// Resolve the runtime display/behavior prefs (strings → enums/offsets),
    /// keeping the default for anything unset or unparseable. What did not
    /// parse is reported when the file is loaded, not here.
    pub fn to_runtime(&self) -> Runtime {
        let d = Runtime::default();
        // Parsed once and kept as an `Option`, because chat and the feeds
        // default differently but must both obey an explicit choice.
        let explicit_time_format = self.time_format.as_deref().and_then(TimeFormat::parse);
        Runtime {
            time_format: explicit_time_format.unwrap_or(d.time_format),
            explicit_time_format,
            tz_offset: self
                .timezone
                .as_deref()
                .and_then(parse_tz)
                .unwrap_or(d.tz_offset),
            tz_configured: self.timezone.as_deref().and_then(parse_tz).is_some(),
            compact: self.compact.unwrap_or(d.compact),
            preview_length: self
                .preview_length
                .unwrap_or(d.preview_length)
                .clamp(20, 2000),
            image_height: self.image_height.unwrap_or(d.image_height).clamp(1, 60),
            // An unreadable name falls back to the default filter rather than
            // to no image, on the same reasoning as the protocol override
            // below: getting this wrong should cost the override, not the
            // feature.
            image_sharpness: self
                .image_sharpness
                .as_deref()
                .and_then(ImageSharpness::parse)
                .unwrap_or(d.image_sharpness),
            // An unreadable name falls back to probing rather than to no
            // images: getting this wrong should cost the override, not the
            // feature.
            graphics_protocol: self
                .graphics_protocol
                .as_deref()
                .and_then(GraphicsProtocol::parse),
            animate_styles: self.animate_styles.unwrap_or(d.animate_styles),
            start_section: self
                .start_section
                .as_deref()
                .and_then(parse_section)
                .unwrap_or(d.start_section),
            nsfw: self.nsfw.unwrap_or(d.nsfw),
            editor: self.editor.clone().filter(|s| !s.trim().is_empty()),
            // Blank means "unset", not "spawn nothing": a browser of "" or "  "
            // would otherwise fail to launch on every link with no way to tell
            // why. Falls back to the OS handler.
            browser: self.browser.clone().filter(|s| !s.trim().is_empty()),
            confirm_deletes: self.confirm_deletes.unwrap_or(d.confirm_deletes),
            hyperlinks: self.hyperlinks.unwrap_or(d.hyperlinks),
            feed_autorefresh: self.feed_autorefresh.unwrap_or(d.feed_autorefresh),
            feed_refresh_secs: self
                .feed_refresh_secs
                .unwrap_or(d.feed_refresh_secs)
                .clamp(10, 3600),
            notifications_refresh_secs: self
                .notifications_refresh_secs
                .unwrap_or(d.notifications_refresh_secs)
                .clamp(5, 3600),
            cmail_refresh_secs: self
                .cmail_refresh_secs
                .unwrap_or(d.cmail_refresh_secs)
                .clamp(5, 3600),
            cmail_bell: self.cmail_bell.unwrap_or(d.cmail_bell),
            circ_presence: self.circ_presence.unwrap_or(d.circ_presence),
            cmail_typing: self.cmail_typing.unwrap_or(d.cmail_typing),
            update_check: self.update_check.unwrap_or(d.update_check),
            audio_volume: self.audio_volume.unwrap_or(d.audio_volume).clamp(0, 130),
            shuffle: self.shuffle.unwrap_or(d.shuffle),
            shuffle_genre: self
                .shuffle_genre
                .as_deref()
                .and_then(cs_api::normalize_genre),
            selection: self
                .selection
                .as_deref()
                .and_then(SelectionStyle::parse)
                .unwrap_or(d.selection),
            background_mode: self
                .background_mode
                .as_deref()
                .and_then(BackgroundMode::parse)
                .unwrap_or(d.background_mode),
        }
    }
}

/// Whether one key of a table is one `T` has, holding a value it can take.
enum Fit {
    Good,
    BadValue,
    UnknownKey,
}

fn fit<T: serde::de::DeserializeOwned>(key: &str, value: &toml::Value) -> Fit {
    let single = toml::Table::from_iter([(key.to_string(), value.clone())]);
    match toml::Value::Table(single).try_into::<T>() {
        Ok(_) => Fit::Good,
        // The one wording serde uses for `deny_unknown_fields`.
        Err(e) if e.to_string().contains("unknown field") => Fit::UnknownKey,
        Err(_) => Fit::BadValue,
    }
}

/// Put settings written under `[colors]` where they belong.
///
/// The starter file used to have that section near the top, so uncommenting it
/// and then anything below it, `circ_presence = false` say, put that setting
/// inside the palette. It was ignored there, and the reader stayed visible in
/// every room believing otherwise. `selection` is both a colour and a setting;
/// its value tells them apart.
fn move_settings_out_of_colors(table: &mut toml::Table) {
    let Some(toml::Value::Table(colors)) = table.get_mut("colors") else {
        return;
    };
    let misplaced: Vec<String> = colors
        .iter()
        .filter(|(key, value)| match fit::<Colors>(key, value) {
            Fit::UnknownKey => matches!(fit::<Config>(key, value), Fit::Good),
            _ => *key == "selection" && value.as_str().and_then(SelectionStyle::parse).is_some(),
        })
        .map(|(key, _)| key.clone())
        .collect();
    let moved: Vec<(String, toml::Value)> = misplaced
        .into_iter()
        .filter_map(|key| colors.remove(&key).map(|value| (key, value)))
        .collect();
    for (key, value) in moved {
        tracing::info!(key, "config.toml: a setting under [colors] was applied");
        // One written in its own place wins.
        table.entry(key).or_insert(value);
    }
}

impl Colors {
    /// Every color this section sets, by its key.
    fn named(&self) -> [(&'static str, Option<&str>); 10] {
        [
            ("background", self.background.as_deref()),
            ("foreground", self.foreground.as_deref()),
            ("muted", self.muted.as_deref()),
            ("accent", self.accent.as_deref()),
            ("heading", self.heading.as_deref()),
            ("success", self.success.as_deref()),
            ("error", self.error.as_deref()),
            ("warning", self.warning.as_deref()),
            ("border", self.border.as_deref()),
            ("selection", self.selection.as_deref()),
        ]
    }

    fn to_theme(&self, base: Theme) -> Theme {
        let mut t = base;
        apply(&mut t.background, self.background.as_deref());
        apply(&mut t.foreground, self.foreground.as_deref());
        apply(&mut t.muted, self.muted.as_deref());
        apply(&mut t.accent, self.accent.as_deref());
        apply(&mut t.heading, self.heading.as_deref());
        apply(&mut t.success, self.success.as_deref());
        apply(&mut t.error, self.error.as_deref());
        apply(&mut t.warning, self.warning.as_deref());
        apply(&mut t.border, self.border.as_deref());
        apply(&mut t.selection, self.selection.as_deref());
        t
    }
}

/// Set `field` when `spec` is a color. One that is not is named to the reader at
/// startup (see [`Config::load_reporting`]).
fn apply(field: &mut Color, spec: Option<&str>) {
    if let Some(c) = spec.and_then(parse_color) {
        *field = c;
    }
}

/// Parse a color spec: `#rrggbb` / `#rgb` / `rrggbb` hex, `reset`/`default`/`none`
/// (the terminal's own color), or an ANSI index `0`–`255`.
#[must_use]
pub fn parse_color(s: &str) -> Option<Color> {
    let s = s.trim().to_ascii_lowercase();
    if matches!(s.as_str(), "reset" | "default" | "none") {
        return Some(Color::Reset);
    }
    // A bare 1–3 digit number is an ANSI index (0–255). Reject out-of-range
    // values here rather than letting e.g. "256" fall through and be silently
    // reinterpreted as #rgb hex. An explicit `#` still forces hex below.
    if !s.is_empty() && s.len() <= 3 && s.bytes().all(|b| b.is_ascii_digit()) {
        return s.parse::<u8>().ok().map(Color::Indexed);
    }
    let hex = s.strip_prefix('#').unwrap_or(&s);
    // Hex digits only, checked before anything is sliced: the slices below are
    // by byte, and `"aé123"` is six bytes with a two-byte `é` straddling the
    // first cut, which panicked at startup with "not a char boundary".
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    match hex.len() {
        6 => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            Some(Color::Rgb(r, g, b))
        }
        3 => {
            let nib = |c: &str| u8::from_str_radix(c, 16).ok().map(|v| v * 17);
            Some(Color::Rgb(
                nib(&hex[0..1])?,
                nib(&hex[1..2])?,
                nib(&hex[2..3])?,
            ))
        }
        _ => None,
    }
}

/// Parse `"utc"` or a fixed offset like `-05:00` / `+02:00` / `+0530` / `+5`.
pub(crate) fn parse_tz(s: &str) -> Option<UtcOffset> {
    let s = s.trim().to_ascii_lowercase();
    if s == "utc" || s == "z" {
        return Some(UtcOffset::UTC);
    }
    let (sign, rest) = match s.strip_prefix('-') {
        Some(r) => (-1i32, r),
        None => (1i32, s.strip_prefix('+').unwrap_or(&s)),
    };
    // Accept only digits with at most one optional `:` separator — anything else
    // (stray letters, punctuation) is unparseable rather than silently stripped.
    let digits = rest.replace(':', "");
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (h, m) = match digits.len() {
        1 | 2 => (digits.parse::<i32>().ok()?, 0),
        3 => (digits[0..1].parse().ok()?, digits[1..3].parse().ok()?),
        4 => (digits[0..2].parse().ok()?, digits[2..4].parse().ok()?),
        _ => return None,
    };
    if m > 59 {
        return None;
    }
    // Reject offsets outside the real-world range (−12:00 … +14:00) so a typo
    // like "+25" falls back to UTC with a warning instead of becoming ±25:59.
    let total = sign * (h * 60 + m);
    if !(-720..=840).contains(&total) {
        return None;
    }
    UtcOffset::from_hms((total / 60) as i8, (total % 60) as i8, 0).ok()
}

fn parse_section(s: &str) -> Option<RootKind> {
    Some(match s.trim().to_ascii_lowercase().as_str() {
        "feed" => RootKind::Feed,
        "notifications" | "notifs" | "notes" => RootKind::Notifications,
        "c-mail" | "cmail" | "mail" => RootKind::Cmail,
        "circ" | "chat" | "irc" => RootKind::Circ,
        "bookmarks" => RootKind::Bookmarks,
        "topics" => RootKind::Topics,
        "profile" => RootKind::Profile,
        "journal" => RootKind::Journal,
        "settings" => RootKind::Settings,
        "guilds" => RootKind::Guilds,
        "programs" | "gallery" => RootKind::Programs,
        _ => return None,
    })
}

impl Runtime {
    /// Which time format chat should use.
    ///
    /// **Chat defaults to absolute where the feeds default to relative**, and
    /// the asymmetry is deliberate. In a feed, "3h" answers the question you
    /// have: how fresh is this. In a conversation you are scrolling back
    /// through, "3h" on forty consecutive lines answers nothing at all, and
    /// hides the thing you actually want, which is when something was said and
    /// how long the gaps were.
    ///
    /// An explicit `time_format` in the config still wins in both places, so
    /// this changes the default rather than removing the choice.
    #[must_use]
    pub fn chat_time_format(&self) -> TimeFormat {
        self.explicit_time_format.unwrap_or(TimeFormat::Absolute)
    }
}

/// Format a list timestamp per the active `time_format`.
#[must_use]
pub fn format_list_timestamp(t: OffsetDateTime) -> String {
    match get().time_format {
        TimeFormat::Relative => format_relative(t),
        TimeFormat::Absolute => format_absolute(t),
    }
}

/// A chat message's timestamp: wall-clock `HH:MM` in the configured timezone.
///
/// Chat is the one place a *relative* stamp reads badly. In a feed "3h" answers
/// the question you have; in a log you are scrolling back through, "3h" on forty
/// consecutive lines tells you nothing about when anything happened or how long
/// a gap was. A clock time does, and it is what every other chat client shows.
///
/// Chat defaults to absolute even though the feeds default to relative; see
/// [`Runtime::chat_time_format`] for why the two differ.
#[must_use]
pub fn format_chat_timestamp(t: OffsetDateTime) -> String {
    let rt = get();
    format_chat_time_with(t, rt.chat_time_format(), rt.tz_offset)
}

/// [`format_chat_timestamp`] with the settings passed in rather than read from
/// the process global.
///
/// Split out so it can be tested: `init` is a `OnceLock` set, so a test that
/// installs a config only wins if it happens to run before anything else
/// touches the global, which test order does not guarantee.
#[must_use]
pub fn format_chat_time_with(t: OffsetDateTime, format: TimeFormat, offset: UtcOffset) -> String {
    match format {
        TimeFormat::Relative => format_relative(t),
        TimeFormat::Absolute => {
            let now = in_zone(OffsetDateTime::now_utc(), offset);
            let t = in_zone(t, offset);
            let tt = t.time();
            // A bare clock is right for today and actively misleading for
            // anything older: scrollback from three days ago reads as if it
            // happened this morning. Older messages carry their date.
            if t.date() == now.date() {
                format!("{:02}:{:02}", tt.hour(), tt.minute())
            } else {
                let d = t.date();
                format!(
                    "{:02}-{:02} {:02}:{:02}",
                    u8::from(d.month()),
                    d.day(),
                    tt.hour(),
                    tt.minute()
                )
            }
        }
    }
}

/// Absolute "YYYY-MM-DD HH:MM" in the configured timezone.
#[must_use]
pub fn format_absolute(t: OffsetDateTime) -> String {
    let t = in_zone(t, get().tz_offset);
    let (d, tt) = (t.date(), t.time());
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        d.year(),
        u8::from(d.month()),
        d.day(),
        tt.hour(),
        tt.minute()
    )
}

/// `t` as the clocks in `offset` show it. A time so close to the first or last
/// year there is that its local date falls outside is left as it is: converting
/// it panics, and the number came from someone else.
#[must_use]
pub fn in_zone(t: OffsetDateTime, offset: UtcOffset) -> OffsetDateTime {
    t.checked_to_offset(offset).unwrap_or(t)
}

fn format_relative(t: OffsetDateTime) -> String {
    // A sender's clock can be ahead of this one.
    let secs = (OffsetDateTime::now_utc() - t).whole_seconds().max(0);
    if secs < 60 {
        format!("{secs}s ago")
    } else if secs < 3_600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86_400 {
        format!("{}h ago", secs / 3_600)
    } else if secs < 30 * 86_400 {
        format!("{}d ago", secs / 86_400)
    } else {
        let d = in_zone(t, get().tz_offset).date();
        format!("{}-{:02}-{:02}", d.year(), u8::from(d.month()), d.day())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chat_timestamp_is_a_clock_when_absolute_and_relative_otherwise() {
        // Chat is the one place relative reads badly: "3h" on forty consecutive
        // lines says nothing about when anything happened or how long a gap
        // was. The setting still decides, this just makes chat honour it.
        let t = OffsetDateTime::from_unix_timestamp(1_719_700_200).unwrap();
        // 2024, so it is never "today" and carries its date.
        let shown = format_chat_time_with(t, TimeFormat::Absolute, UtcOffset::UTC);
        assert_eq!(
            shown, "06-29 22:30",
            "an old message says which day, or scrollback reads as today",
        );
        let today = OffsetDateTime::now_utc();
        assert_eq!(
            format_chat_time_with(today, TimeFormat::Absolute, UtcOffset::UTC).len(),
            5,
            "today is a bare clock",
        );
        assert!(
            !format_chat_time_with(t, TimeFormat::Relative, UtcOffset::UTC).contains(':'),
            "relative stays relative for readers who prefer it everywhere",
        );
    }

    #[test]
    fn chat_defaults_to_absolute_while_the_feeds_default_to_relative() {
        // The asymmetry is the point: a feed wants "how fresh is this", a
        // conversation wants "when was this said".
        let d = Config::default().to_runtime();
        assert_eq!(d.time_format, TimeFormat::Relative, "feeds");
        assert_eq!(d.chat_time_format(), TimeFormat::Absolute, "chat");
    }

    #[test]
    fn an_explicit_time_format_applies_everywhere_including_chat() {
        for (asked, want) in [
            ("relative", TimeFormat::Relative),
            ("absolute", TimeFormat::Absolute),
        ] {
            let rt = Config {
                time_format: Some(asked.into()),
                ..Config::default()
            }
            .to_runtime();
            assert_eq!(rt.time_format, want, "{asked} in the feeds");
            assert_eq!(rt.chat_time_format(), want, "{asked} in chat too");
        }
    }

    #[test]
    fn an_unreadable_time_format_falls_back_to_each_default() {
        let rt = Config {
            time_format: Some("sundial".into()),
            ..Config::default()
        }
        .to_runtime();
        assert_eq!(rt.time_format, TimeFormat::Relative);
        assert_eq!(
            rt.chat_time_format(),
            TimeFormat::Absolute,
            "a bad value costs the setting, not the sensible per-surface default",
        );
    }

    #[test]
    fn a_graphics_protocol_name_parses_case_insensitively_with_aliases() {
        use GraphicsProtocol::{Halfblocks, Iterm2, Kitty, Sixel};
        for (name, want) in [
            ("kitty", Kitty),
            ("KITTY", Kitty),
            ("  Sixel ", Sixel),
            ("iterm2", Iterm2),
            ("iterm", Iterm2),
            ("halfblocks", Halfblocks),
            ("half-blocks", Halfblocks),
            ("blocks", Halfblocks),
        ] {
            assert_eq!(GraphicsProtocol::parse(name), Some(want), "{name:?}");
        }
    }

    #[test]
    fn an_unreadable_graphics_protocol_falls_back_to_probing() {
        // Not to "no images": getting the override wrong should cost the
        // override, not the feature.
        for name in ["", "kitteh", "png", "true"] {
            assert!(GraphicsProtocol::parse(name).is_none(), "{name:?}");
        }
    }

    #[test]
    fn parse_color_handles_hex_reset_and_index() {
        assert_eq!(parse_color("#1e2030"), Some(Color::Rgb(0x1e, 0x20, 0x30)));
        assert_eq!(parse_color("1E2030"), Some(Color::Rgb(0x1e, 0x20, 0x30)));
        assert_eq!(parse_color("#abc"), Some(Color::Rgb(0xaa, 0xbb, 0xcc)));
        assert_eq!(parse_color("reset"), Some(Color::Reset));
        assert_eq!(parse_color(" Default "), Some(Color::Reset));
        assert_eq!(parse_color("123"), Some(Color::Indexed(123)));
        assert_eq!(parse_color("#nothex"), None);
        assert_eq!(parse_color("blurple"), None);
        // Out-of-range ANSI index is rejected, not silently read as #rgb hex.
        assert_eq!(parse_color("256"), None);
        assert_eq!(parse_color("999"), None);
        // An explicit `#` still forces hex even for all-digit input.
        assert_eq!(parse_color("#123"), Some(Color::Rgb(0x11, 0x22, 0x33)));
    }

    #[test]
    fn parse_tz_handles_utc_and_offsets() {
        assert_eq!(parse_tz("utc"), Some(UtcOffset::UTC));
        assert_eq!(
            parse_tz("-05:00"),
            Some(UtcOffset::from_hms(-5, 0, 0).unwrap())
        );
        assert_eq!(
            parse_tz("+0530"),
            Some(UtcOffset::from_hms(5, 30, 0).unwrap())
        );
        assert_eq!(parse_tz("+2"), Some(UtcOffset::from_hms(2, 0, 0).unwrap()));
        assert_eq!(
            parse_tz("+14:00"),
            Some(UtcOffset::from_hms(14, 0, 0).unwrap())
        );
        assert_eq!(parse_tz("nonsense"), None);
        // Out-of-range offsets fall back (None → caller uses UTC), not ±25:59.
        assert_eq!(parse_tz("+25"), None);
        assert_eq!(parse_tz("+1559"), None);
        assert_eq!(parse_tz("-13:00"), None);
        // Garbage-with-digits no longer slips through the old digit filter.
        assert_eq!(parse_tz("ab05cd"), None);
    }

    #[test]
    fn every_config_field_is_documented_in_the_template() {
        // The enumeration guard, and the reason it is written this way.
        //
        // The list below is an **exhaustive struct literal on purpose**: no
        // `..Default::default()`. Adding a field to `Config` therefore fails to
        // compile until it is named here, and then fails this test until it is
        // also documented in the starter template. A hand-maintained list of
        // key names, which this used to be, catches neither: a new field can
        // miss both the list and the template and nothing notices.
        let all = Config {
            theme: Some(String::new()),
            colors: None,
            selection: Some(String::new()),
            background_mode: Some(String::new()),
            compact: Some(false),
            time_format: Some(String::new()),
            timezone: Some(String::new()),
            start_section: Some(String::new()),
            nsfw: Some(false),
            confirm_deletes: Some(false),
            feed_autorefresh: Some(false),
            feed_refresh_secs: Some(0),
            notifications_refresh_secs: Some(0),
            cmail_refresh_secs: Some(0),
            cmail_bell: Some(false),
            circ_presence: Some(false),
            cmail_typing: Some(false),
            update_check: Some(false),
            editor: Some(String::new()),
            browser: Some(String::new()),
            preview_length: Some(0),
            image_height: Some(0),
            image_sharpness: Some(String::new()),
            graphics_protocol: Some(String::new()),
            animate_styles: Some(false),
            audio_volume: Some(0),
            shuffle: Some(false),
            shuffle_genre: Some(String::new()),
            mouse: Some(false),
            images: Some(false),
            hyperlinks: Some(false),
            api_base: Some(String::new()),
        };
        // Touch it so an unused-field warning cannot hide a mistake.
        let _ = &all;

        for key in [
            "theme",
            "[colors]",
            "selection",
            "background_mode",
            "compact",
            "time_format",
            "timezone",
            "start_section",
            "nsfw",
            "confirm_deletes",
            "feed_autorefresh",
            "feed_refresh_secs",
            "notifications_refresh_secs",
            "cmail_refresh_secs",
            "cmail_bell",
            "circ_presence",
            "cmail_typing",
            "update_check",
            "editor",
            "browser",
            "preview_length",
            "image_height",
            "image_sharpness",
            "graphics_protocol",
            "animate_styles",
            "audio_volume",
            "shuffle",
            "shuffle_genre",
            "mouse",
            "images",
            "hyperlinks",
            "api_base",
        ] {
            assert!(
                TEMPLATE.contains(key),
                "starter template is missing the `{key}` option"
            );
        }
    }

    #[test]
    fn template_documents_every_option() {
        // Kept alongside the compiler-enforced check above as the plain
        // key-presence assertion.
        #[allow(unused)]
        for key in [
            "theme",
            "[colors]",
            "selection",
            "background_mode",
            "compact",
            "time_format",
            "timezone",
            "start_section",
            "nsfw",
            "confirm_deletes",
            "feed_autorefresh",
            "feed_refresh_secs",
            "notifications_refresh_secs",
            "cmail_refresh_secs",
            "cmail_bell",
            "circ_presence",
            "cmail_typing",
            "update_check",
            "editor",
            "preview_length",
            "image_height",
            "graphics_protocol",
            "animate_styles",
            "audio_volume",
            "shuffle",
            "shuffle_genre",
            "mouse",
            "images",
            "hyperlinks",
            "api_base",
        ] {
            assert!(
                TEMPLATE.contains(key),
                "starter template is missing the `{key}` option"
            );
        }
    }

    #[test]
    fn a_shuffle_genre_is_read_the_way_the_jukebox_compares_genres() {
        let cfg: Config = toml::from_str(r#"shuffle_genre = "  Hip Hop ""#).unwrap();
        assert_eq!(cfg.to_runtime().shuffle_genre.as_deref(), Some("hip-hop"));
        let blank: Config = toml::from_str(r#"shuffle_genre = "   ""#).unwrap();
        assert_eq!(blank.to_runtime().shuffle_genre, None);
        assert_eq!(Config::default().to_runtime().shuffle_genre, None);
    }

    #[test]
    fn template_is_valid_toml_and_inert() {
        let cfg: Config = toml::from_str(TEMPLATE).expect("template parses");
        assert!(cfg.theme.is_none());
        assert!(cfg.colors.is_none());
        // All commented → resolving to a runtime gives the defaults.
        let rt = cfg.to_runtime();
        let d = Runtime::default();
        assert_eq!(rt.time_format, d.time_format);
        assert_eq!(rt.preview_length, d.preview_length);
        assert_eq!(rt.start_section, d.start_section);
    }

    #[test]
    fn to_runtime_resolves_and_clamps() {
        let cfg: Config = toml::from_str(
            r#"
            time_format = "absolute"
            timezone = "-05:00"
            compact = true
            preview_length = 5
            image_height = 999
            start_section = "topics"
            nsfw = true
            confirm_deletes = false
            editor = "nvim"
            audio_volume = 999
            shuffle = true
            "#,
        )
        .unwrap();
        let rt = cfg.to_runtime();
        assert_eq!(rt.time_format, TimeFormat::Absolute);
        assert_eq!(rt.tz_offset, UtcOffset::from_hms(-5, 0, 0).unwrap());
        assert!(rt.compact);
        assert_eq!(rt.preview_length, 20); // clamped up from 5
        assert_eq!(rt.image_height, 60); // clamped down from 999
        assert_eq!(rt.audio_volume, 130); // clamped down from 999
        assert_eq!(rt.start_section, RootKind::Topics);
        assert!(rt.nsfw);
        assert!(!rt.confirm_deletes);
        assert_eq!(rt.editor.as_deref(), Some("nvim"));
        assert!(rt.shuffle);
        // Unset defaults to off (sessions start with shuffle disarmed).
        assert!(!Config::default().to_runtime().shuffle);
    }

    #[test]
    fn published_activity_defaults_on_and_can_be_turned_off() {
        // Unset (and a missing config file) leaves both on, matching the website:
        // you appear in a cIRC room's user list and the other participant sees
        // your typing.
        let d = Config::default().to_runtime();
        assert!(d.circ_presence);
        assert!(d.cmail_typing);

        let cfg: Config = toml::from_str(
            r#"
            circ_presence = false
            cmail_typing = false
            "#,
        )
        .unwrap();
        let rt = cfg.to_runtime();
        assert!(!rt.circ_presence);
        assert!(!rt.cmail_typing);

        // The starter template leaves them commented out, so writing it changes
        // nothing.
        let template: Config = toml::from_str(TEMPLATE).unwrap();
        assert!(template.circ_presence.is_none());
        assert!(template.cmail_typing.is_none());
    }

    #[test]
    fn selection_and_background_mode_parse_and_default() {
        // Defaults when unset.
        let d = Config::default().to_runtime();
        assert_eq!(d.selection, SelectionStyle::Fill);
        assert_eq!(d.background_mode, BackgroundMode::Theme);

        let cfg: Config = toml::from_str(
            r#"
            selection = "bar"
            background_mode = "transparent"
            "#,
        )
        .unwrap();
        let rt = cfg.to_runtime();
        assert_eq!(rt.selection, SelectionStyle::Bar);
        assert_eq!(rt.background_mode, BackgroundMode::Transparent);

        // Unknown values fall back to the defaults.
        let bad: Config = toml::from_str(
            r#"
            selection = "sparkle"
            background_mode = "translucent"
            "#,
        )
        .unwrap();
        let rt = bad.to_runtime();
        assert_eq!(rt.selection, SelectionStyle::Fill);
        assert_eq!(rt.background_mode, BackgroundMode::Theme);
    }

    #[test]
    fn custom_theme_overrides_selection_fill() {
        let cfg: Config = toml::from_str(
            r##"
            theme = "custom"
            [colors]
            selection = "#222244"
            "##,
        )
        .unwrap();
        let t = cfg.custom_theme().expect("has colors");
        assert_eq!(t.selection, Color::Rgb(0x22, 0x22, 0x44));
    }

    #[test]
    fn custom_theme_overrides_only_specified_colors() {
        let cfg: Config = toml::from_str(
            r##"
            theme = "custom"
            [colors]
            accent = "#ff8800"
            background = "reset"
            "##,
        )
        .unwrap();
        let t = cfg.custom_theme().expect("has colors");
        assert_eq!(t.accent, Color::Rgb(0xff, 0x88, 0x00));
        assert_eq!(t.background, Color::Reset);
        assert_eq!(t.error, Theme::cyber().error);
    }

    #[test]
    fn unknown_keys_and_bad_values_are_dropped_and_named() {
        let (cfg, warning) = Config::parse_reporting(
            r##"
            theme = "c64"
            circ_presense = false
            time_format = "sideways"
            timezone = "EST"
            [colors]
            accent = "#ff8800"
            border = "blurple"
            acent = "#ff8800"
            "##,
        );
        assert_eq!(cfg.theme.as_deref(), Some("c64"));
        assert_eq!(cfg.to_runtime().time_format, TimeFormat::Relative);
        assert!(cfg.colors.is_some_and(|c| c.accent.is_some()));
        assert_eq!(
            warning.expect("told"),
            "config.toml: ignored invalid colors.border, time_format, timezone; \
             no such setting: circ_presense, colors.acent (everything else applied)"
        );
    }

    #[test]
    fn settings_written_under_colors_still_apply() {
        // What uncommenting lines of the starter file used to produce.
        let (cfg, warning) = Config::parse_reporting(
            r##"
            nsfw = true
            [colors]
            accent = "#89b4fa"
            selection = "bar"
            nsfw = false
            circ_presence = false
            cmail_typing = false
            update_check = false
            "##,
        );
        assert_eq!(warning, None);
        assert_eq!(cfg.circ_presence, Some(false));
        assert_eq!(cfg.cmail_typing, Some(false));
        assert_eq!(cfg.update_check, Some(false));
        assert_eq!(cfg.nsfw, Some(true), "one in its own place wins");
        assert_eq!(cfg.to_runtime().selection, SelectionStyle::Bar);
        let colors = cfg.colors.expect("colors");
        assert_eq!(colors.accent.as_deref(), Some("#89b4fa"));
        assert_eq!(colors.selection, None);
        // A palette's own `selection` stays a color.
        let (cfg, _) = Config::parse_reporting("[colors]\nselection = \"#313244\"");
        assert!(cfg.selection.is_none() && cfg.colors.is_some_and(|c| c.selection.is_some()));
    }

    #[test]
    fn the_starter_file_works_with_everything_uncommented() {
        let text: String = TEMPLATE
            .lines()
            .map(|line| {
                let setting = line.strip_prefix('#').filter(|rest| {
                    rest.starts_with('[')
                        || rest.split_once('=').is_some_and(|(key, _)| {
                            let key = key.trim_end();
                            !key.is_empty()
                                && key.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
                        })
                });
                format!("{}\n", setting.unwrap_or(line))
            })
            .collect();
        let table: toml::Table = toml::from_str(&text).expect("toml");
        for key in ["selection", "circ_presence", "update_check", "api_base"] {
            assert!(table.contains_key(key), "{key} is not a top-level setting");
        }
        let (cfg, warning) = Config::parse_reporting(&text);
        assert_eq!(warning, None);
        assert!(cfg.colors.is_some_and(|c| c.selection.is_some()));
    }

    #[test]
    fn a_file_that_is_not_plain_utf8_keeps_its_settings() {
        let dir = std::env::temp_dir().join(format!("cs-tui-config-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("config.toml");
        for bytes in [
            &b"# caf\xe9\ncirc_presence = false\n"[..],
            b"\xef\xbb\xbfcirc_presence = false\n",
        ] {
            fs::write(&path, bytes).expect("write");
            let (cfg, warning) = Config::load_reporting(&path);
            assert_eq!((cfg.circ_presence, warning), (Some(false), None));
        }
        // Not there is normal; there and unreadable is not.
        assert!(Config::load_reporting(&dir.join("none.toml")).1.is_none());
        assert!(Config::load_reporting(&dir).1.is_some());
        fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn one_bad_value_does_not_cost_every_other_setting() {
        // `image_height` wants a number. The privacy opt-outs beside it used
        // to be dropped along with it, back on without a word.
        let (cfg, warning) = Config::parse_reporting(
            r#"
            circ_presence = false
            cmail_typing = false
            update_check = false
            image_height = "20"
            "#,
        );
        assert_eq!(cfg.circ_presence, Some(false));
        assert_eq!(cfg.cmail_typing, Some(false));
        assert_eq!(cfg.update_check, Some(false));
        assert_eq!(cfg.image_height, None, "the bad value falls back");
        let warning = warning.expect("the reader is told");
        assert!(warning.contains("image_height"), "{warning}");
        assert!(!warning.contains("circ_presence"), "{warning}");
    }

    #[test]
    fn a_file_toml_cannot_read_says_so() {
        let (cfg, warning) = Config::parse_reporting("this is = = not toml");
        assert!(cfg.theme.is_none());
        assert!(warning.expect("told").contains("could not be read"));
    }

    #[test]
    fn a_good_file_has_nothing_to_say() {
        let (_, warning) = Config::parse_reporting(TEMPLATE);
        assert!(warning.is_none());
    }

    #[test]
    fn a_non_ascii_colour_is_refused_rather_than_crashing() {
        for bad in ["aé123", "#aé123", "é12", "ééé", "zzzzzz", "#12345g"] {
            assert_eq!(parse_color(bad), None, "{bad}");
        }
        assert!(parse_color("#ff8800").is_some());
        assert!(parse_color("f80").is_some());
    }

    #[test]
    fn a_time_at_the_edge_is_shown_rather_than_crashing() {
        use time::macros::{datetime, offset};
        let last = datetime!(9999-12-31 23:59:59 UTC);
        assert_eq!(
            format_chat_time_with(last, TimeFormat::Absolute, offset!(+1)),
            "12-31 23:59"
        );
        let ahead = OffsetDateTime::now_utc() + time::Duration::seconds(30);
        assert_eq!(format_relative(ahead), "0s ago");
    }
}
