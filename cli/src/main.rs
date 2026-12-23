use std::io::{self, BufWriter};
use std::path::PathBuf;
use std::time::Duration;
use crossterm::{
    event::{self, Event},
    execute, queue,
    style::SetBackgroundColor,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
    cursor::{Hide, Show},
};
use ratatui::{backend::CrosstermBackend, Terminal};
use anyhow::Result;

mod config;
mod install;
mod markdown;
mod palette;
mod termquery;
mod tui;

use tui::AppState;

/// The terminal the whole app draws through. See `main` for why stdout is
/// wrapped in a [`BufWriter`].
type Tui = Terminal<CrosstermBackend<BufWriter<io::Stdout>>>;

const HELP: &str = "\
mdc — Terminal file browser and Markdown viewer

USAGE:
    mdc [OPTIONS] [PATH]

ARGS:
    <PATH>    Directory or file to open (defaults to the current directory)

OPTIONS:
    -g, --gui          Open the file (or current directory) in the MarkDown Commander GUI and exit
    -h, --help         Print help information
    -v, --version      Print version information, install source and whether it's out of date
        --self-update  Update this install (rebuild from its local checkout, or reinstall from crates.io/git)
        --debug-image  Print detected terminal image-protocol capabilities and exit";

/// Version line shared by `-v`/`--version` and the top of `-h`/`--help`, and
/// mirrored in the TUI's welcome/help screen (see `tui::get_welcome_text`).
fn version_line() -> String {
    let dirty = match env!("GIT_DIRTY") {
        "dirty" => "-dirty",
        _ => "",
    };
    format!(
        "{} {} (commit {}{}, {}; built {})",
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION"),
        env!("GIT_HASH"),
        dirty,
        env!("GIT_COMMIT_DATE"),
        env!("BUILD_DATE"),
    )
}

/// Runs the same terminal capability query the TUI uses at startup and prints
/// the result, without entering the alternate screen. Useful for diagnosing
/// why inline images fall back to halfblocks in a given terminal/session
/// (e.g. over SSH) without having to read escape-sequence output by eye.
fn debug_image() {
    for (name, val) in [
        "TERM",
        "TERM_PROGRAM",
        "WEZTERM_EXECUTABLE",
        "KONSOLE_VERSION",
        "SSH_TTY",
        "SSH_CONNECTION",
        "TMUX",
        "TMUX_PANE",
    ]
    .map(|name| (name, std::env::var(name)))
    {
        println!("{name}={val:?}");
    }

    println!("is_tmux={:?}", termquery::is_tmux());
    if let Ok(pane) = std::env::var("TMUX_PANE") {
        let allow_passthrough = std::process::Command::new("tmux")
            .args(["show-options", "-p", "-t", &pane, "-v", "allow-passthrough"])
            .output();
        match allow_passthrough {
            Ok(out) => println!(
                "tmux_allow_passthrough={:?}",
                String::from_utf8_lossy(&out.stdout).trim()
            ),
            Err(e) => println!("tmux_allow_passthrough query failed: {e:?}"),
        }
        let version = std::process::Command::new("tmux").arg("-V").output();
        match version {
            Ok(out) => println!("tmux_version={:?}", String::from_utf8_lossy(&out.stdout).trim()),
            Err(e) => println!("tmux_version query failed: {e:?}"),
        }
    }

    let raw_was_enabled = enable_raw_mode().is_ok();
    let picker = ratatui_image::picker::Picker::from_query_stdio_with_options(
        ratatui_image::picker::cap_parser::QueryStdioOptions {
            terminal_background_color_osc: true,
            ..Default::default()
        },
    );
    // The standalone (non-passthrough) background query the TUI falls back on;
    // inside tmux this is the only one of the two that gets an answer.
    let osc11_background = termquery::query_background();
    let is_wezterm = termquery::is_wezterm();
    if raw_was_enabled {
        let _ = disable_raw_mode();
    }

    let mut picker_background = None;
    match picker {
        Ok((p, capabilities)) => {
            println!("protocol_type={:?}", p.protocol_type());
            println!("font_size={:?}", p.font_size());
            println!("capabilities={capabilities:?}");
            picker_background = capabilities.iter().find_map(|cap| {
                if let ratatui_image::picker::Capability::Background(r, g, b) = *cap {
                    Some((r, g, b))
                } else {
                    None
                }
            });
        }
        Err(e) => println!("query failed: {e:?}"),
    }

    println!("osc11_background={osc11_background:?}");
    println!(
        "light_mode={:?}",
        palette::is_light_mode(picker_background.or(osc11_background))
    );
    println!("xtversion_is_wezterm={is_wezterm:?}");
}

/// Tears the terminal down, stops the process with SIGTSTP (the same signal
/// the kernel would send for Ctrl-Z outside of raw mode), and restores the
/// terminal once the shell resumes us with SIGCONT. A no-op on non-Unix
/// platforms, which have no equivalent job-control signal.
fn suspend(terminal: &mut Tui) -> Result<()> {
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen, Show)?;

    #[cfg(unix)]
    unsafe {
        libc::raise(libc::SIGTSTP);
    }

    enable_raw_mode()?;
    execute!(terminal.backend_mut(), EnterAlternateScreen, Hide)?;
    // Repainting the freshly re-entered alternate screen is left to the
    // caller's `needs_clear` handling, which erases in the app's own
    // background color instead of the terminal's.
    Ok(())
}

/// Leaves the TUI, runs `--self-update` in the plain terminal, and on success
/// replaces this process with the freshly built binary (reopening the current
/// file or folder). On failure, waits for Enter and returns to the TUI.
fn run_update_and_restart(terminal: &mut Tui, app: &AppState) -> Result<()> {
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen, Show)?;

    let updated = match install::self_update() {
        Ok(ok) => ok,
        Err(e) => {
            eprintln!("mdc: {e}");
            false
        }
    };

    if updated {
        let reopen = app.selected_file.clone().unwrap_or_else(|| app.current_dir.clone());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Use the path resolved at startup: once the binary has been
            // replaced, `current_exe()` on Linux reports "<path> (deleted)".
            if let Some(exe) = install::status().exe.clone() {
                println!("\nUpdated — restarting mdc…");
                // `exec` only returns on failure.
                let err = std::process::Command::new(exe).arg(&reopen).exec();
                eprintln!("mdc: couldn't restart: {err}");
            }
        }
        #[cfg(not(unix))]
        let _ = reopen;
        println!("\nUpdated. Restart mdc to use the new version.");
    }
    print!("\nPress Enter to return to mdc… ");
    let _ = io::Write::flush(&mut io::stdout());
    let _ = io::stdin().read_line(&mut String::new());

    enable_raw_mode()?;
    execute!(terminal.backend_mut(), EnterAlternateScreen, Hide)?;
    Ok(())
}

/// Repaints the whole screen in the app's background color and makes the next
/// draw redraw every cell.
///
/// Erasing normally uses the terminal's *default* background (terminals erase
/// with whatever background color is currently selected), so a clear on a light
/// terminal flashes white for as long as it takes the following repaint to
/// land. Selecting our own background first makes the erase paint in the app's
/// color, so the clear is invisible.
///
/// `Terminal::clear()` snapshots the cursor position first via a DSR query,
/// which blocks on a reply from the terminal. Right after startup (before any
/// key event has round-tripped through the terminal yet — e.g. dropping
/// straight into the editor for a freshly-created command-line file) that reply
/// can race with — or simply never arrive in time for — this query, hanging the
/// whole app. `Terminal::resize()` clears and resets the internal diff buffers
/// the same way but, for our always-fullscreen viewport, never restores a
/// cursor position and so never queries for one.
fn clear_to_background(terminal: &mut Tui, bg: (u8, u8, u8)) -> Result<()> {
    let (r, g, b) = bg;
    // Queued, not executed: the clear below is what flushes, so the color
    // selection travels in the same write and is guaranteed to already be in
    // effect when the terminal erases.
    queue!(
        terminal.backend_mut(),
        SetBackgroundColor(crossterm::style::Color::Rgb { r, g, b })
    )?;
    terminal.resize(terminal.size()?.into())?;
    Ok(())
}

/// Handles a command-line path that doesn't exist yet: asks the user whether
/// to create it. If yes, creates an empty file at that path and returns it so
/// the caller can proceed as if it had already existed. If no (or input
/// can't be read, e.g. non-interactive stdin), falls back to the path's
/// parent directory instead.
fn prompt_create_missing_path(path: &std::path::Path) -> Option<PathBuf> {
    print!("{} does not exist. Create it? [y/N] ", path.display());
    let _ = io::Write::flush(&mut io::stdout());

    let mut answer = String::new();
    let create = io::stdin().read_line(&mut answer).is_ok()
        && matches!(answer.trim().to_lowercase().as_str(), "y" | "yes");

    if create {
        match std::fs::File::create(path) {
            Ok(_) => Some(path.to_path_buf()),
            Err(e) => {
                eprintln!("Warning: failed to create {}: {e}", path.display());
                path.parent().map(|p| p.to_path_buf())
            }
        }
    } else {
        path.parent().map(|p| p.to_path_buf())
    }
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();

    let mut launch_gui = false;
    for arg in &args[1..] {
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{}\n\n{HELP}", version_line());
                return Ok(());
            }
            "-v" | "--version" => {
                println!("{}\n{}", version_line(), install::version_details());
                return Ok(());
            }
            "--self-update" => {
                return match install::self_update() {
                    Ok(true) => {
                        println!("\nUpdated.");
                        Ok(())
                    }
                    Ok(false) => std::process::exit(1),
                    Err(e) => {
                        eprintln!("mdc: {e}");
                        std::process::exit(1)
                    }
                };
            }
            "--debug-image" => {
                debug_image();
                return Ok(());
            }
            "-g" | "--gui" => launch_gui = true,
            _ => {}
        }
    }

    let path_arg = args[1..].iter().find(|a| !a.starts_with('-'));

    // `--gui` hands off to the desktop app instead of starting the TUI. If a
    // path was given, open it; otherwise just launch the app.
    if launch_gui {
        match path_arg {
            Some(arg) => tui::open_in_gui(arg)?,
            None => tui::launch_gui()?,
        }
        return Ok(());
    }
    // Tracks whether a command-line path was just created because it didn't
    // exist yet, so the file can be opened straight into the editor instead
    // of the viewer, which would otherwise just show an empty screen.
    let mut open_new_file_in_editor = false;
    let initial_path = if let Some(arg) = path_arg {
        let path = PathBuf::from(arg);
        if path.exists() {
            Some(path)
        } else {
            let created = prompt_create_missing_path(&path);
            open_new_file_in_editor = created.as_deref() == Some(path.as_path());
            created
        }
    } else {
        std::env::current_dir().ok()
    };

    // Work out the install source / pending changes off the UI thread; the
    // help screen shows it once it's ready.
    std::thread::spawn(|| {
        install::status();
    });

    let original_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic_info| {
        let _ = disable_raw_mode();
        let _ = execute!(std::io::stdout(), LeaveAlternateScreen, Show);
        original_hook(panic_info);
    }));

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, Hide)?;

    // `io::Stdout` buffers only 1 KiB, which a full-screen repaint overflows
    // many times over, so the frame reaches the terminal as a stream of partial
    // writes and paints visibly top to bottom. Buffering the whole frame leaves
    // it to ratatui's own end-of-draw flush to decide when it hits the wire.
    let backend = CrosstermBackend::new(BufWriter::new(stdout));
    let mut terminal: Tui = Terminal::new(backend)?;

    let mut app = AppState::new(initial_path, open_new_file_in_editor);

    // The alternate screen starts out at the terminal's default background;
    // paint it in the app's colors before the first frame lands on it.
    clear_to_background(&mut terminal, app.palette.bg_rgb())?;

    // tmux's `allow-passthrough` forwards escape sequences straight to the
    // real terminal without first syncing its cursor to tmux's pane-relative
    // position, so an image transmitted in the same flush as the cursor move
    // that positions it can land at the wrong spot (often (0,0)) or not show
    // up at all. Only relevant when actually running inside tmux, so this is
    // resolved once up front rather than re-checked every frame.
    let in_tmux = termquery::is_tmux();
    // Overridable for diagnosis: over SSH the gap has to cover tmux relaying
    // through the outer ssh session to the real (remote) terminal, not just
    // tmux's own local processing, so the right value may be much larger
    // than what a bare local tmux setup needs. Try e.g.
    // `MDCMD_TMUX_IMAGE_DELAY_MS=50 mdc` if images are still misplaced.
    let tmux_image_delay = std::env::var("MDCMD_TMUX_IMAGE_DELAY_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(Duration::from_millis(2));
    let trace_tmux_images = std::env::var("MDCMD_DEBUG_TMUX_IMAGES").is_ok();
    let mut last_image_signature = None;

    while !app.quit {
        if app.needs_clear {
            clear_to_background(&mut terminal, app.palette.bg_rgb())?;
            app.needs_clear = false;
        }
        app.poll_fs_events();

        if in_tmux {
            let has_image = app.image_protocol.is_some() || !app.image_blocks.is_empty();
            let signature = (
                app.selected_file.clone(),
                app.scroll_offset,
                app.last_content_area,
                app.fullscreen,
            );
            if has_image && last_image_signature.as_ref() != Some(&signature) {
                // Draw once with images suppressed to settle the surrounding
                // layout and cursor state, flush, give tmux a moment to relay
                // that to the real terminal, then draw again with the image
                // included so only its cells actually hit the wire this
                // time. Same underlying bug (and fix) as
                // https://github.com/sxyazi/yazi/issues/1064.
                if trace_tmux_images {
                    eprintln!("[tmux-images] resync: signature={signature:?} delay={tmux_image_delay:?}\r");
                }
                app.suppress_images_this_frame = true;
                terminal.draw(|f| app.draw(f))?;
                app.suppress_images_this_frame = false;
                std::thread::sleep(tmux_image_delay);
                last_image_signature = Some(signature);
            }
        }
        terminal.draw(|f| app.draw(f))?;

        // Deferred until after the first real draw so `last_content_area`
        // reflects the actual terminal size (it starts out as a placeholder
        // rect) before the PTY is sized off of it.
        if app.pending_edit {
            app.pending_edit = false;
            app.edit_current_file()?;
        }

        // An inline editor session needs to redraw promptly as the child
        // process produces output; the plain viewer doesn't change between
        // keystrokes, so a slower poll is fine there.
        let poll_interval = if app.pty_session.is_some() { 16 } else { 100 };
        if event::poll(Duration::from_millis(poll_interval))? {
            if let Event::Key(key) = event::read()? {
                if key.kind == event::KeyEventKind::Press {
                    app.handle_key(key)?;
                    if app.suspend_requested {
                        app.suspend_requested = false;
                        suspend(&mut terminal)?;
                        app.needs_clear = true;
                    }
                    if app.update_requested {
                        app.update_requested = false;
                        run_update_and_restart(&mut terminal, &app)?;
                        app.needs_clear = true;
                    }
                }
            }
        }
    }

    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        Show
    )?;
    
    Ok(())
}
