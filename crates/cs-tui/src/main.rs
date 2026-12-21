use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Parser;
use cs_api::Client;

mod config;
mod mouse;
mod prefs;
mod session;
mod ui;
mod update;

use config::Config;
use prefs::Prefs;
use session::Session;
use ui::{theme::ThemeKind, App};

#[derive(Debug, Parser)]
#[command(
    about = "TUI client for cyberspace.online",
    disable_version_flag = true
)]
struct Cli {
    /// Print version, and a newer release if an earlier update check found one.
    #[arg(short = 'V', long)]
    version: bool,

    /// Run against the in-memory mock client (no network). Not yet implemented.
    #[arg(long)]
    mock: bool,

    /// Verbose tracing to the log file (RUST_LOG-compatible).
    #[arg(long)]
    debug: bool,

    /// Skip terminal image-graphics detection and rendering. Avoids the one-time
    /// startup capability query, for a faster launch.
    #[arg(long)]
    no_images: bool,

    /// Capture the scroll wheel for in-app scrolling. OFF by default so the
    /// terminal keeps native mouse behavior — drag to select/copy text and
    /// ctrl/cmd-click to open links. With `--mouse`, the wheel scrolls but text
    /// selection then needs Shift+drag.
    #[arg(long)]
    mouse: bool,

    /// Path to the config file (default: <XDG_CONFIG_HOME>/cs-tui/config.toml).
    /// When given explicitly, the file must exist — it is never auto-created.
    #[arg(long, env = "CS_TUI_CONFIG")]
    config: Option<PathBuf>,
}

/// Owns the runtime explicitly so shutdown can be bounded.
///
/// Dropping a runtime waits for its blocking pool, and DNS resolution runs
/// there and cannot be cancelled. Since the terminal is restored before this
/// returns, an unbounded wait would leave an invisible process holding the
/// shell for as long as a slow or blackholed resolver takes. Whatever is still
/// in flight by then is best-effort anyway: a presence withdrawal, a typing
/// clear, an update check.
/// Map our config name onto `ratatui-image`'s protocol enum.
fn protocol_type(p: crate::config::GraphicsProtocol) -> ratatui_image::picker::ProtocolType {
    use ratatui_image::picker::ProtocolType;
    match p {
        crate::config::GraphicsProtocol::Kitty => ProtocolType::Kitty,
        crate::config::GraphicsProtocol::Iterm2 => ProtocolType::Iterm2,
        crate::config::GraphicsProtocol::Sixel => ProtocolType::Sixel,
        crate::config::GraphicsProtocol::Halfblocks => ProtocolType::Halfblocks,
    }
}

fn main() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(run());
    runtime.shutdown_timeout(std::time::Duration::from_millis(250));
    result
}

async fn run() -> Result<()> {
    let cli = Cli::parse();

    if cli.version {
        println!("{}", version_line(cli.config.as_deref()));
        return Ok(());
    }

    init_tracing(cli.debug);

    if cli.mock {
        anyhow::bail!("--mock flag is not yet implemented (lands in phase 7)");
    }

    // Config: resolve the path (--config / $CS_TUI_CONFIG override the default).
    // An explicit path must already exist — we never auto-create a template
    // there, so a typo'd `--config` fails loudly instead of silently writing
    // defaults and loading them. Only the default location gets a starter
    // template dropped on first run.
    let explicit_config = cli.config.is_some();
    let config_path = cli
        .config
        .clone()
        .or_else(Config::default_path)
        .unwrap_or_else(|| PathBuf::from("config.toml"));
    if explicit_config {
        if !config_path.exists() {
            anyhow::bail!(
                "config file not found: {} (an explicit --config path must exist)",
                config_path.display()
            );
        }
    } else {
        Config::write_template_if_absent(&config_path);
    }
    let (cfg, config_warning) = Config::load_reporting(&config_path);
    config::init(cfg.to_runtime());
    config::set_config_path(config_path.clone());
    let custom_theme = cfg.custom_theme();

    // API base: config.toml `api_base` > built-in default.
    let api_base = cfg.api_base.as_deref();
    let client = build_client(api_base).context("build api client")?;

    let saved = match Session::load() {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(error = %e, "session load failed; starting fresh");
            None
        }
    };

    let prefill_email = saved.as_ref().map(|s| s.email.clone()).unwrap_or_default();
    let mut has_session = false;
    if let Some(s) = saved {
        if s.tokens.is_authenticated() {
            client.set_tokens(s.tokens).await;
            has_session = true;
        }
    }

    // Theme precedence: saved prefs (last cycled in-app) > config.toml `theme`
    // > cyber.
    let prefs = Prefs::load();
    let mut theme_kind = prefs
        .theme
        .as_deref()
        .or(cfg.theme.as_deref())
        .map(ThemeKind::from_name)
        .unwrap_or(ThemeKind::Cyber);
    if theme_kind == ThemeKind::Custom && custom_theme.is_none() {
        tracing::warn!("theme is \"custom\" but config.toml has no [colors]; using cyber");
        theme_kind = ThemeKind::Cyber;
    }
    // Detect terminal image-graphics support before entering the alternate
    // screen (the query reads/writes stdio). `None` → images aren't rendered.
    // Skipping the query (config `images = false` or `--no-images`) is also a
    // faster launch (no one-time capability cost).
    let render_images = cfg.images.unwrap_or(true) && !cli.no_images;
    let picker = if !render_images {
        tracing::info!("image rendering disabled");
        None
    } else {
        // Pin the capability-query timeout: ratatui-image's default rose to
        // 2000ms in v11, so set it explicitly to keep a ~1s ceiling on
        // terminals that never answer the query. Since v12 it bounds the whole
        // query rather than each read, which is what a ceiling should mean.
        let query_opts = ratatui_image::picker::cap_parser::QueryStdioOptions {
            timeout_ms: 1000,
            ..Default::default()
        };
        match ratatui_image::picker::Picker::from_query_stdio_with_options(query_opts) {
            Ok(mut p) => {
                // The probe answers both "which protocol" and "what size is a
                // cell", and only the first is ever wrong. So an override
                // replaces the protocol on a successful probe rather than
                // skipping it: the font metrics are still the real ones.
                if let Some(forced) = config::get().graphics_protocol {
                    p.set_protocol_type(protocol_type(forced));
                    tracing::info!(protocol = ?p.protocol_type(), "terminal image graphics forced by config");
                } else {
                    tracing::info!(protocol = ?p.protocol_type(), "terminal image graphics detected");
                }
                Some(p)
            }
            Err(e) => match config::get().graphics_protocol {
                // A terminal that refuses the query can still be capable, and
                // the override exists exactly for that case. Fall back to a
                // conservative cell size, since the probe never told us one.
                Some(forced) => {
                    tracing::info!(error = %e, ?forced, "graphics probe failed; using the configured protocol");
                    // `from_fontsize` is deprecated in favour of the query we
                    // just watched fail, and `halfblocks()` would pin the
                    // protocol we are overriding. Constructing from an explicit
                    // cell size is the only way to honour the override when the
                    // terminal will not answer, so the deprecation is allowed
                    // here deliberately. 8x16 is the common default; a wrong
                    // guess only affects aspect ratio, not whether it draws.
                    #[allow(deprecated)]
                    let mut p = ratatui_image::picker::Picker::from_fontsize(
                        ratatui_image::FontSize::new(8, 16),
                    );
                    p.set_protocol_type(protocol_type(forced));
                    Some(p)
                }
                None => {
                    tracing::info!(error = %e, "no terminal image graphics; using [image] placeholders");
                    None
                }
            },
        }
    };

    let terminal = ratatui::init();
    // ratatui's panic hook restores raw mode and the alternate screen, but not
    // the terminal-global modes we toggle below (bracketed paste, mouse
    // reporting). Chain a hook that resets them first, so a panic doesn't leave
    // the user's shell wrapping every paste in ESC[200~ markers.
    install_terminal_cleanup_panic_hook();
    // Bracketed paste: the terminal wraps pasted text so it arrives as one
    // `Event::Paste` instead of a flood of keystrokes. The built-in editor and
    // the single-line input fields consume it; multi-line clipboards no longer
    // replay as individual Enter presses.
    let _ = crossterm::execute!(std::io::stdout(), crossterm::event::EnableBracketedPaste);
    let mut app = App::with_theme(client, prefill_email, theme_kind, custom_theme);
    app.set_image_picker(picker);
    // On screen, not only in the log: a setting that silently did not apply
    // (a privacy opt-out, say) is worth a moment of the reader's attention.
    if let Some(warning) = config_warning {
        app.warn_at_startup(warning);
    }
    if has_session {
        app.enter_feed_initial();
    }
    // By default we do NOT grab the mouse, so the terminal keeps native
    // selection (drag to copy) and link handling (ctrl/cmd-click to open OSC 8
    // links). `--mouse` or config `mouse = true` opts into button + SGR
    // scroll-wheel reporting (no motion tracking, so the wheel is one event per
    // notch); text selection then needs Shift+drag.
    let capture_mouse = cli.mouse || cfg.mouse.unwrap_or(false);
    if capture_mouse {
        mouse::set_captured(true);
    }
    let run_result = app.run(terminal).await;
    if capture_mouse {
        mouse::set_captured(false);
    }
    let _ = crossterm::execute!(std::io::stdout(), crossterm::event::DisableBracketedPaste);
    ratatui::restore();

    // After the restore, so the line lands in the shell's scrollback instead of
    // on an alternate screen that is about to vanish.
    if let Some(release) = run_result? {
        eprintln!(
            "cs-tui {} is available (you have {}): {}",
            release.version,
            update::current_version(),
            release.url
        );
    }
    Ok(())
}

/// The `--version` line. Read from disk only, so it never touches the network,
/// writes nothing (not even the starter config), and says nothing about a newer
/// release when `update_check = false`.
fn version_line(config: Option<&Path>) -> String {
    let checks = config
        .map(Path::to_path_buf)
        .or_else(Config::default_path)
        .filter(|p| p.exists())
        .is_none_or(|p| Config::load_reporting(&p).0.to_runtime().update_check);
    let last_seen = checks.then(|| Prefs::peek().last_seen_version).flatten();
    update::version_line(update::current_version(), last_seen.as_deref())
}

/// Chain a panic hook (over the one `ratatui::init()` installed) that resets the
/// terminal-global modes we toggle — bracketed paste and mouse reporting — which
/// ratatui's own restore does not touch. Runs before ratatui's hook, so the
/// modes are cleared while the alternate screen is still active.
fn install_terminal_cleanup_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        use std::io::Write;
        let mut out = std::io::stdout();
        let _ = crossterm::execute!(out, crossterm::event::DisableBracketedPaste);
        // Mirror mouse::write_reporting(false) (modes 1006/1000).
        let _ = out.write_all(b"\x1b[?1006l\x1b[?1000l");
        let _ = out.flush();
        prev(info);
    }));
}

fn init_tracing(verbose: bool) {
    use tracing_subscriber::{fmt, EnvFilter};
    let default_level = if verbose { "debug" } else { "warn" };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new(format!("cs_tui={default_level},cs_api={default_level}"))
    });

    // Logs go to a file under the XDG state dir (e.g. ~/.local/state/cs-tui/
    // cs-tui.log). Writing to stderr would corrupt the alternate-screen TUI, so
    // the file is the default sink; we only fall back to stderr if the log file
    // can't be opened (e.g. no home directory).
    match log_appender() {
        Some(appender) => {
            let _ = fmt()
                .with_env_filter(filter)
                .with_target(false)
                .with_ansi(false)
                .with_writer(appender)
                .try_init();
        }
        None => {
            let _ = fmt()
                .with_env_filter(filter)
                .with_target(false)
                .with_writer(std::io::stderr)
                .try_init();
        }
    }
}

/// Resolve the XDG state directory, create it, and return a blocking file
/// appender that writes `cs-tui.log`. `None` if no directory can be resolved.
fn log_appender() -> Option<tracing_appender::rolling::RollingFileAppender> {
    let dir = log_dir()?;
    std::fs::create_dir_all(&dir).ok()?;
    Some(tracing_appender::rolling::never(dir, "cs-tui.log"))
}

/// The directory log files live in: the XDG state dir on Linux
/// (`~/.local/state/cs-tui`), falling back to the local data dir elsewhere.
fn log_dir() -> Option<std::path::PathBuf> {
    let dirs = directories::ProjectDirs::from("online", "cyberspace", "cs-tui")?;
    Some(
        dirs.state_dir()
            .unwrap_or_else(|| dirs.data_local_dir())
            .to_path_buf(),
    )
}

fn build_client(api_base: Option<&str>) -> Result<Client> {
    let mut b = Client::builder();
    if let Some(s) = api_base {
        b = b.base_url_str(s).context("invalid config api_base")?;
    }
    b.build().context("build cs_api client")
}
