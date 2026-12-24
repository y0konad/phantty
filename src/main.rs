//! Phantty — Ultra-lightweight, zero-idle-CPU terminal emulator in Rust.

mod foreground;
mod config;
mod font;
mod input;
mod pty;
mod renderer;
mod surface;
mod term;
mod windows;

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};
use winit::platform::wayland::WindowAttributesExtWayland;
use winit::window::{Window, WindowAttributes, WindowId};

use config::{Config, BUILTIN_THEMES};
use font::FontAtlas;
use pty::Pty;
use surface::PresentSurface;
use term::{GridPoint, MouseMode, Selection, Terminal};
use windows::{BarCache, Windows};

/// How often at most the tab names are re-read from `/proc`.
const IDENTITY_INTERVAL: std::time::Duration = std::time::Duration::from_millis(200);
/// Minimum interval between presents (~125 Hz cap): smooth on 120/144 Hz panels
/// while coalescing output floods into a single frame.
const FRAME_BUDGET: std::time::Duration = std::time::Duration::from_millis(8);
/// Delay before retrying a frame dropped because the compositor still owns the buffer.
const PRESENT_RETRY: std::time::Duration = std::time::Duration::from_millis(4);
/// Maximum bytes drained per reader burst before yielding a redraw wakeup so
/// sustained output floods (e.g. `yes`, huge logs) keep live FPS and instant Ctrl+C.
const MAX_BURST_BYTES: usize = 256 * 1024;
/// Maximum wall time spent inside one reader burst drain before waking the UI thread.
const MAX_BURST_TIME: std::time::Duration = std::time::Duration::from_millis(4);
/// Brief coalesce window (in ms) when a chunk looks like the first half of a split
/// TUI animation redraw (cursor hidden / jumped up / erased), eliminating torn frames
/// and flashing block cursors without adding latency to normal keystroke echo.
const TUI_COALESCE_MS: i32 = 2;
/// Debounce window before sending `TIOCSWINSZ` (`SIGWINCH`) to shells during
/// animated tiling/drag resizes (e.g. `niri`'s smooth column resize sends 15-30
/// intermediate sizes over ~200 ms). Avoids stale wide prompts autowrapping into
/// an already-narrowed grid and leaving ghost rows / blank-line drift behind.
const PTY_RESIZE_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(60);

#[derive(Debug)]
enum UserEvent {
    /// Output arrived on the tab with this id.
    PtyOutput(u64),
    /// The reader thread of the window with this id reached EOF/HUP.
    PtyExited(u64),
}

/// Runtime state of one window: its own terminal, pty and child.
/// The `id` lets a `PtyExited` / `PtyOutput` event be matched back to this window
/// even after the user closed or reordered the others.
struct Tab {
    id: u64,
    term: Arc<Mutex<Terminal>>,
    pty: Pty,
    redraw_pending: Arc<AtomicBool>,
}

struct CliArgs {
    config_path: Option<PathBuf>,
    command: Option<Vec<String>>,
}

/// Minimum grid width in cells: a full-width (double-cell) glyph must always fit.
const MIN_GRID_COLS: usize = 2;
const MIN_GRID_ROWS: usize = 1;

/// Grid size in cells for a framebuffer of `width` x `height` pixels.
///
/// The integer cell metrics are the single authority: the usable area is the
/// framebuffer minus the padding on both sides, divided down on each axis, and the
/// leftover pixels stay background margin instead of stretching into a partial cell.
fn grid_dimensions(
    width: u32,
    height: u32,
    padding_x: u32,
    padding_y: u32,
    cell_width: usize,
    cell_height: usize,
) -> (usize, usize) {
    let cell_width = cell_width.max(1);
    let cell_height = cell_height.max(1);
    let usable_w = width.saturating_sub(padding_x.saturating_mul(2)) as usize;
    let usable_h = height.saturating_sub(padding_y.saturating_mul(2)) as usize;
    let cols = (usable_w / cell_width).max(MIN_GRID_COLS);
    let rows = (usable_h / cell_height).max(MIN_GRID_ROWS);
    (cols, rows)
}

/// Map a pointer position to a grid cell `(row, col)` of a `cols` x `rows` grid.
/// Coordinates outside the framebuffer (or inside the padding or the leftover
/// margin) clamp into `0..rows` / `0..cols` (S2).
fn pixel_to_cell_pos(
    x: f64,
    y: f64,
    padding_x: u32,
    padding_y: u32,
    cell_width: usize,
    cell_height: usize,
    cols: usize,
    rows: usize,
) -> (usize, usize) {
    let cell_width = cell_width.max(1);
    let cell_height = cell_height.max(1);
    let px = (x as isize - padding_x as isize).max(0) as usize;
    let py = (y as isize - padding_y as isize).max(0) as usize;
    let col = (px / cell_width).min(cols.saturating_sub(1));
    let row = (py / cell_height).min(rows.saturating_sub(1));
    (row, col)
}

/// Largest paste payload forwarded to the PTY, in bytes after sanitizing.
///
/// A very large clipboard (a whole log, an editor's text dump) would otherwise
/// block the event loop in one `write_all` and flood the shell's input buffer,
/// so the payload is clipped to 1 MiB.
const PASTE_MAX_BYTES: usize = 1024 * 1024;

/// Shape clipboard text into a payload that cannot inject keystrokes (S2).
///
/// Every `ESC` (`0x1b`) byte is dropped: a control sequence can only start with
/// it, so the text can never close the bracketed paste early (`ESC [ 2 0 1 ~`)
/// nor emit any other escape. `\n`, `\t` and `\r` survive, because pasting a
/// multi-line command is legitimate. The result is clipped to `PASTE_MAX_BYTES`
/// without splitting a `char`.
fn paste_payload(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        if ch == '\x1b' {
            continue;
        }
        if out.len() + ch.len_utf8() > PASTE_MAX_BYTES {
            break;
        }
        out.push(ch);
    }
    out
}

fn parse_cli() -> Option<CliArgs> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut config_path = None;
    let mut command = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "+list-themes" => {
                for t in BUILTIN_THEMES {
                    println!("{}", t.name);
                }
                return None;
            }
            "+show-config" => {
                let cfg = Config::load(config_path.as_deref());
                print!("{}", cfg.format_display());
                return None;
            }
            "--version" | "-v" => {
                println!("phantty {}", env!("CARGO_PKG_VERSION"));
                return None;
            }
            "--help" | "-h" => {
                println!(
                    "phantty {} — Ultra-lightweight, zero-idle-CPU terminal emulator in Rust\n\n\
                     USAGE:\n  phantty [OPTIONS] [-e COMMAND [ARGS...]]\n\n\
                     OPTIONS:\n  \
                     +list-themes          List built-in color themes\n  \
                     +show-config          Print effective configuration\n  \
                     --config <PATH>       Load configuration from PATH\n  \
                     -e <CMD> [ARGS...]    Execute command instead of default shell\n  \
                     -v, --version         Print version\n  \
                     -h, --help            Print this help\n\n\
                     SHORTCUTS:\n  \
                     Ctrl+Shift+C / V      Copy / Paste\n  \
                     Ctrl+Shift+A          Copy all terminal text\n  \
                     Ctrl+Shift+T / Q      New / close window\n  \
                     Ctrl+Shift+Left/Right Previous / next window\n  \
                     Ctrl+Shift+1..9       Jump to window N\n  \
                     Ctrl+= / - / 0        Zoom font in / out / reset\n  \
                     Shift+PgUp / PgDn     Scrollback navigation\n  \
                     Ctrl+Shift+R          Reload config",
                    env!("CARGO_PKG_VERSION")
                );
                return None;
            }
            "--config" | "-c" => {
                if let Some(p) = args.get(i + 1) {
                    config_path = Some(PathBuf::from(p));
                    i += 1;
                }
            }
            "-e" => {
                if i + 1 < args.len() {
                    command = Some(args[i + 1..].to_vec());
                }
                break;
            }
            _ => {}
        }
        i += 1;
    }

    Some(CliArgs {
        config_path,
        command,
    })
}

struct App {
    config_path: Option<PathBuf>,
    config: Config,
    base_font_size: f32,
    command: Option<Vec<String>>,
    proxy: EventLoopProxy<UserEvent>,

    window: Option<Arc<Window>>,
    surface: Option<PresentSurface>,

    fonts: FontAtlas,
    /// Alias to the active tab's terminal, kept in step with `windows`/`tabs`.
    term: Arc<Mutex<Terminal>>,
    windows: Windows,
    /// Last bar row, keyed on `(Windows::revision, cols)` so an unchanged bar
    /// costs no layout or allocation per frame.
    bar_cache: BarCache,
    /// When the tab names were last read from `/proc`.
    identity_probed: Option<Instant>,
    /// Deadline of the read postponed by the throttle.
    identity_due: Option<Instant>,
    /// Deadline for a redraw postponed by the frame budget or a busy buffer.
    retry_due: Option<Instant>,
    /// Deadline to flush debounced `TIOCSWINSZ` (`SIGWINCH`) after a resize settles.
    pty_resize_due: Option<Instant>,
    /// When the last frame actually reached the compositor.
    last_present: Instant,
    /// Bands (bar, terminal rows, bottom padding) changed by the previous frame
    /// but not necessarily present in the buffer the next frame writes, because
    /// the presenter alternates two buffers. See `renderer::FrameDamage`.
    carry: Vec<bool>,
    /// Toast label drawn in the previous frame, to detect show/change/disappear.
    last_toast: Option<&'static str>,
    tabs: Vec<Tab>,
    /// Closed tab child PIDs awaiting non-blocking `waitpid(WNOHANG)` so closed tabs
    /// never leave zombie `<defunct>` processes behind.
    pending_reap: Vec<libc::pid_t>,
    next_tab_id: u64,
    /// Total screen rows (bar + visible window), from the last resize.
    screen_rows: usize,
    os_title: String,

    modifiers: ModifiersState,
    scale_factor: f32,
    focused: bool,
    mouse_pos: (f64, f64),
    mouse_down: bool,
    scroll_pixel_accum: f64,
    last_click_time: Instant,
    click_count: u8,
    clipboard: Option<arboard::Clipboard>,
    copied_toast: Option<(Instant, &'static str)>,
}

impl App {
    fn new(cli: CliArgs, proxy: EventLoopProxy<UserEvent>) -> Result<Self, String> {
        let config = Config::load(cli.config_path.as_deref());
        let base_font_size = config.font_size;
        let fonts = FontAtlas::load(
            &config.font_family,
            config.font_size,
            config.line_trim as usize,
        )?;

        let init_rows = ((config.window_height.saturating_sub(config.window_padding_y * 2))
            as usize
            / fonts.cell_height)
            .max(4);

        // Minimal 1x1 placeholder until `resumed()` spawns Tab 0 at the real size,
        // avoiding a wasted full-grid + alt-grid allocation at startup.
        let term = Arc::new(Mutex::new(Terminal::new(
            1,
            1,
            0,
            config.cursor_style,
            config.foreground,
            config.background,
        )));

        // The clipboard connection is opened on first use: connecting to the
        // Wayland data-control protocol costs startup time nobody needs until a
        // copy or a paste actually happens.
        let clipboard = None;

        Ok(Self {
            config_path: cli.config_path,
            config,
            base_font_size,
            command: cli.command,
            proxy,
            window: None,
            surface: None,
            fonts,
            term,
            windows: Windows::new(),
            bar_cache: BarCache::new(),
            identity_probed: None,
            identity_due: None,
            retry_due: None,
            pty_resize_due: None,
            last_present: Instant::now() - Duration::from_secs(1),
            carry: Vec::new(),
            last_toast: None,
            tabs: Vec::new(),
            pending_reap: Vec::new(),
            next_tab_id: 0,
            screen_rows: init_rows,
            os_title: "Phantty".to_string(),
            modifiers: ModifiersState::empty(),
            scale_factor: 1.0,
            focused: true,
            mouse_pos: (0.0, 0.0),
            mouse_down: false,
            scroll_pixel_accum: 0.0,
            last_click_time: Instant::now() - Duration::from_secs(10),
            click_count: 0,
            clipboard,
            copied_toast: None,
        })
    }

    /// Spawn the pty and its kernel-blocking reader for one window.
    fn spawn_pty_and_reader(
        &mut self,
        term: Arc<Mutex<Terminal>>,
        id: u64,
        redraw_pending: Arc<AtomicBool>,
        cols: usize,
        rows: usize,
    ) -> Result<Pty, String> {
        let pty = Pty::spawn(
            &self.config.shell,
            self.command.as_deref(),
            cols,
            rows,
            self.fonts.cell_width,
            self.fonts.cell_height,
        )
        .map_err(|e| format!("Failed to spawn PTY: {}", e))?;

        // The reader gets its own duplicated master and wakeup descriptors with CLOEXEC:
        // closing a tab signals `wake_fd` so the reader exits poll(-1) immediately,
        // closes its master fd, and releases `Arc<Mutex<Terminal>>` even if the child
        // ignores SIGHUP.
        let dup_master = unsafe { libc::fcntl(pty.master_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if dup_master < 0 {
            return Err(format!(
                "Failed to duplicate PTY fd: {}",
                std::io::Error::last_os_error()
            ));
        }
        let reader_fd = unsafe { OwnedFd::from_raw_fd(dup_master) };
        let dup_wake = unsafe { libc::fcntl(pty.wake_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if dup_wake < 0 {
            return Err(format!(
                "Failed to duplicate wakeup fd: {}",
                std::io::Error::last_os_error()
            ));
        }
        let wake_fd = unsafe { OwnedFd::from_raw_fd(dup_wake) };

        let fd = reader_fd.as_raw_fd();
        let wfd = wake_fd.as_raw_fd();
        let alive = pty.alive_flag();
        let proxy = self.proxy.clone();

        // Dedicated kernel-blocking reader thread: 0% CPU when idle!
        std::thread::Builder::new()
            .name("pty-reader".into())
            .spawn(move || {
                let mut buf = vec![0u8; 65536];
                let mut pfds = [
                    libc::pollfd {
                        fd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: wfd,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];

                let mut sync_deferred = false;
                while alive.load(Ordering::Acquire) {
                    // Block infinitely (-1) when idle for 0.0% CPU; use 100ms safety timeout
                    // only while an app is inside DEC Mode 2026 synchronized output.
                    let timeout_ms = if sync_deferred { 100 } else { -1 };
                    let ready = unsafe { libc::poll(pfds.as_mut_ptr(), 2, timeout_ms) };
                    if ready < 0 {
                        let err = std::io::Error::last_os_error();
                        if err.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        break;
                    }
                    if ready == 0 {
                        // Safety timeout expired during synchronized output: flush frame
                        sync_deferred = false;
                        if !redraw_pending.swap(true, Ordering::AcqRel) {
                            let _ = proxy.send_event(UserEvent::PtyOutput(id));
                        }
                        continue;
                    }
                    if pfds[1].revents != 0 || !alive.load(Ordering::Acquire) {
                        // Tab closed: exit immediately so `reader_fd` and `Terminal` drop.
                        break;
                    }
                    if pfds[0].revents & libc::POLLIN != 0 {
                        // Drain a bounded burst: keeps huge throughput while yielding every
                        // 256 KiB / 4 ms so continuous floods render smoothly and Ctrl+C
                        // never starves on the terminal mutex.
                        let mut eof = false;
                        let mut in_sync = false;
                        let mut coalesced_once = false;
                        let mut drained_any = false;
                        let mut burst_bytes = 0usize;
                        let burst_start = Instant::now();
                        loop {
                            let n = unsafe {
                                libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len())
                            };
                            if n <= 0 {
                                if n < 0 {
                                    let err = std::io::Error::last_os_error();
                                    if err.kind() == std::io::ErrorKind::Interrupted {
                                        continue;
                                    }
                                    if err.kind() == std::io::ErrorKind::WouldBlock {
                                        break;
                                    }
                                }
                                eof = true;
                                break;
                            }
                            drained_any = true;
                            burst_bytes += n as usize;
                            let (responses, sync_now, redraw_in_flight) = {
                                let mut t = term.lock().unwrap();
                                t.process_bytes(&buf[..n as usize]);
                                (
                                    t.take_pty_responses(),
                                    t.modes.synchronized_output,
                                    t.redraw_in_flight(),
                                )
                            };
                            in_sync = sync_now;
                            if !responses.is_empty() {
                                let _ = pty::write_all_fd(fd, &responses);
                            }
                            if !alive.load(Ordering::Acquire)
                                || burst_bytes >= MAX_BURST_BYTES
                                || burst_start.elapsed() >= MAX_BURST_TIME
                            {
                                break;
                            }
                            // Level-triggered probe: is more output already waiting?
                            let mut probe = libc::pollfd {
                                fd,
                                events: libc::POLLIN,
                                revents: 0,
                            };
                            let mut r = unsafe { libc::poll(&mut probe, 1, 0) };
                            if r == 0
                                && !in_sync
                                && redraw_in_flight
                                && !coalesced_once
                                && burst_start.elapsed() < Duration::from_millis(2)
                            {
                                // Brief coalesce for split TUI animation frames (e.g.
                                // hide cursor + erase in write #1, text + show cursor
                                // in write #2 ~0.2 ms later). Zero wait for normal typing.
                                coalesced_once = true;
                                r = unsafe { libc::poll(&mut probe, 1, TUI_COALESCE_MS) };
                            }
                            if r <= 0 {
                                break;
                            }
                            if probe.revents & libc::POLLIN == 0 {
                                if probe.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)
                                    != 0
                                {
                                    eof = true;
                                }
                                break;
                            }
                        }
                        if drained_any {
                            if in_sync {
                                sync_deferred = true;
                            } else {
                                sync_deferred = false;
                                // Coalesce bursts of PTY output into a single wakeup event
                                if !redraw_pending.swap(true, Ordering::AcqRel) {
                                    let _ = proxy.send_event(UserEvent::PtyOutput(id));
                                }
                            }
                        }
                        if eof {
                            break;
                        }
                    } else if pfds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
                    {
                        break;
                    }
                }
                // Drop descriptors before notifying UI so the kernel tears down the PTY now.
                drop(reader_fd);
                drop(wake_fd);
                if alive.load(Ordering::Acquire) {
                    let _ = proxy.send_event(UserEvent::PtyExited(id));
                }
            })
            .map_err(|e| format!("Failed to spawn PTY reader thread: {}", e))?;

        Ok(pty)
    }

    /// The pty of the visible window (the only one that receives input).
    fn active_pty(&self) -> Option<&Pty> {
        let index = self.windows.active_index()?;
        self.tabs.get(index).map(|tab| &tab.pty)
    }

    /// Point the `term` alias at the active tab.
    ///
    /// Selection and display offset live inside each `Terminal`, so switching
    /// keeps them per window instead of resetting them (the smaller change).
    fn activate(&mut self, index: usize) {
        if let Some(tab) = self.tabs.get(index) {
            self.term = Arc::clone(&tab.term);
            // The presented buffer still holds the previous window's pixels.
            self.term.lock().unwrap().mark_all_dirty();
        }
    }

    /// Display name of the configured program (basename, for the bar fallback).
    fn program_name(&self) -> String {
        let raw = self
            .command
            .as_ref()
            .and_then(|cmd| cmd.first())
            .map(String::as_str)
            .unwrap_or(&self.config.shell);
        std::path::Path::new(raw)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(raw)
            .to_string()
    }

    /// Create a window with its own terminal, pty and child, and focus it.
    fn open_window(&mut self, cols: usize, total_rows: usize) -> Result<(), String> {
        let rows = total_rows.saturating_sub(1).max(1);
        let term = Arc::new(Mutex::new(Terminal::new(
            cols,
            rows,
            self.config.scrollback_limit,
            self.config.cursor_style,
            self.config.foreground,
            self.config.background,
        )));
        let (cell_width, cell_height) = (self.fonts.cell_width, self.fonts.cell_height);
        {
            let mut t = term.lock().unwrap();
            t.set_pixel_metrics(
                cell_width,
                cell_height,
                cols * cell_width,
                rows * cell_height,
            );
        }
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        let redraw_pending = Arc::new(AtomicBool::new(false));
        // Spawn before publishing the entry: a failure leaves the model untouched.
        let pty = self.spawn_pty_and_reader(
            Arc::clone(&term),
            id,
            Arc::clone(&redraw_pending),
            cols,
            rows,
        )?;
        let program = self.program_name();
        let index = self.windows.push("", program);
        self.tabs.push(Tab {
            id,
            term,
            pty,
            redraw_pending,
        });
        self.activate(index);
        Ok(())
    }

    /// Reap any closed tab child processes that had not exited yet when their tab dropped.
    fn reap_zombies(&mut self) {
        self.pending_reap.retain(|&pid| {
            let mut status: libc::c_int = 0;
            let r = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
            r == 0
        });
    }

    /// Close the window at `index` (S4) and exit when it was the last one.
    fn close_window(&mut self, event_loop: &ActiveEventLoop, index: usize) {
        if index >= self.windows.len() {
            return;
        }
        // Dropping the tab drops its pty, which wakes its reader and hangs up the child.
        let new_active = self.windows.close(index);
        let removed = self.tabs.remove(index);
        let pid = removed.pty.child_pid();
        drop(removed);
        self.pending_reap.push(pid);
        self.reap_zombies();
        match new_active {
            Some(active) => {
                self.activate(active);
                self.request_redraw();
            }
            None => event_loop.exit(),
        }
    }

    /// Pull OSC 0/2 titles out of every terminal into the window model.
    fn sync_window_titles(&mut self) {
        for (index, tab) in self.tabs.iter().enumerate() {
            let mut term = tab.term.lock().unwrap();
            if !term.title_dirty {
                continue;
            }
            term.title_dirty = false;
            // Compare before cloning: an unchanged title must not allocate, or
            // `set_title` would be called (and the bar cache invalidated) every frame.
            let unchanged = self
                .windows
                .get(index)
                .is_some_and(|entry| entry.title() == term.title);
            if unchanged {
                continue;
            }
            let title = term.title.clone();
            drop(term);
            self.windows.set_title(index, title);
        }
    }

    /// Name every tab after what runs in its foreground (agent or folder).
    ///
    /// Reads `/proc`, so at most once per [`IDENTITY_INTERVAL`]; a skipped read
    /// leaves a deadline behind so the last change is never missed.
    fn sync_window_identities(&mut self) {
        let now = Instant::now();
        if let Some(last) = self.identity_probed {
            if now < last + IDENTITY_INTERVAL {
                self.identity_due = Some(last + IDENTITY_INTERVAL);
                return;
            }
        }
        self.identity_probed = Some(now);
        self.identity_due = None;
        for (index, tab) in self.tabs.iter().enumerate() {
            if let Some((agent, folder)) =
                foreground::probe(tab.pty.master_fd(), tab.pty.child_pid())
            {
                self.windows.set_identity(index, agent, &folder);
            }
        }
    }

    fn grid_size_for_pixels(&self, width: u32, height: u32) -> (usize, usize) {
        grid_dimensions(
            width,
            height,
            self.config.window_padding_x,
            self.config.window_padding_y,
            self.fonts.cell_width,
            self.fonts.cell_height,
        )
    }

    fn pixel_to_cell(&self, x: f64, y: f64) -> (usize, usize) {
        let (cols, window_rows) = {
            let t = self.term.lock().unwrap();
            (t.cols, t.rows)
        };
        // Map through the full screen (bar included) so row 0 is the bar and the
        // first window row is screen row 1.
        let rows = self.screen_rows.max(window_rows + 1);
        let (screen_row, col) = pixel_to_cell_pos(
            x,
            y,
            self.config.window_padding_x,
            self.config.window_padding_y,
            self.fonts.cell_width,
            self.fonts.cell_height,
            cols,
            rows,
        );
        (windows::window_row(screen_row, rows).unwrap_or(0), col)
    }

    fn handle_resize(&mut self, width: u32, height: u32, immediate_pty: bool) {
        if width == 0 || height == 0 {
            return;
        }
        if let Some(ref mut surface) = self.surface {
            surface.resize(width, height);
        }
        let (cols, rows) = self.grid_size_for_pixels(width, height);
        self.screen_rows = rows;
        // S1/S5: the bar takes screen row 0, every window gets `rows - 1` rows.
        let window_rows = rows.saturating_sub(1).max(1);
        let (cell_width, cell_height) = (self.fonts.cell_width, self.fonts.cell_height);
        for tab in &mut self.tabs {
            let mut t = tab.term.lock().unwrap();
            t.resize(cols, window_rows);
            // The pixel size (and so the presented buffers) changed even when the
            // cell grid did not: the whole frame must be repainted.
            t.mark_all_dirty();
            // S2: publish the geometry the renderer draws with, so `CSI 16 t` / `CSI 14 t`
            // report the real numbers instead of the 9x18 fallback.
            t.set_pixel_metrics(
                cell_width,
                cell_height,
                cols * cell_width,
                window_rows * cell_height,
            );
            if immediate_pty {
                // S9: the PTY geometry is the grid in cells plus the grid in pixels, from the
                // same integer cell metrics the grid uses -- never the window size.
                let _ = tab.pty.resize(cols, window_rows, cell_width, cell_height);
            }
        }
        if immediate_pty {
            self.pty_resize_due = None;
        } else {
            self.pty_resize_due = Some(Instant::now() + PTY_RESIZE_DEBOUNCE);
        }
    }

    /// Deliver the settled grid size to every tab's PTY (`TIOCSWINSZ` / `SIGWINCH`).
    fn flush_pty_resize(&mut self) {
        self.pty_resize_due = None;
        let (cell_width, cell_height) = (self.fonts.cell_width, self.fonts.cell_height);
        for tab in &mut self.tabs {
            let (cols, rows) = {
                let t = tab.term.lock().unwrap();
                (t.cols, t.rows)
            };
            let _ = tab.pty.resize(cols, rows, cell_width, cell_height);
        }
    }

    fn copy_selection(&mut self) {
        let text = {
            let t = self.term.lock().unwrap();
            t.selected_text()
        };
        if let Some(txt) = text {
            self.set_clipboard_text(&txt, "COPIED");
        }
    }

    fn copy_all(&mut self) {
        let text = {
            let t = self.term.lock().unwrap();
            t.all_text()
        };
        if let Some(txt) = text {
            self.set_clipboard_text(&txt, "COPIED ALL");
        }
    }

    fn set_clipboard_text(&mut self, text: &str, toast_label: &'static str) {
        if text.is_empty() {
            return;
        }
        if let Some(cb) = self.clipboard() {
            if cb.set_text(text.to_string()).is_ok() {
                self.copied_toast = Some((Instant::now() + Duration::from_millis(1400), toast_label));
                self.request_redraw();
            }
        }
    }

    /// The clipboard handle, created on first use (see `App::new`).
    fn clipboard(&mut self) -> Option<&mut arboard::Clipboard> {
        if self.clipboard.is_none() {
            self.clipboard = arboard::Clipboard::new().ok();
        }
        self.clipboard.as_mut()
    }

    fn paste_clipboard(&mut self) {
        let text = self.clipboard().and_then(|cb| cb.get_text().ok());
        if let Some(txt) = text {
            let bracketed = {
                let mut t = self.term.lock().unwrap();
                t.reset_display_offset();
                t.modes.bracketed_paste
            };
            if let Some(pty) = self.active_pty() {
                let payload = paste_payload(&txt);
                if bracketed {
                    let mut framed = Vec::with_capacity(payload.len() + 12);
                    framed.extend_from_slice(b"\x1b[200~");
                    framed.extend_from_slice(payload.as_bytes());
                    framed.extend_from_slice(b"\x1b[201~");
                    let _ = pty.write_all_async(framed);
                } else {
                    let _ = pty.write_all_async(payload.into_bytes());
                }
            }
        }
    }

    fn reload_config(&mut self) {
        self.config = Config::load(self.config_path.as_deref());
        self.base_font_size = self.config.font_size;
        if let Ok(new_fonts) = FontAtlas::load(
            &self.config.font_family,
            self.config.font_size * self.scale_factor,
            self.config.line_trim as usize,
        ) {
            self.fonts = new_fonts;
        }
        for tab in &self.tabs {
            let mut t = tab.term.lock().unwrap();
            t.theme_fg = self.config.foreground;
            t.theme_bg = self.config.background;
            t.cursor.style = self.config.cursor_style;
            t.mark_all_dirty();
        }
        if let Some(sz) = self.window.as_ref().map(|w| w.inner_size()) {
            self.handle_resize(sz.width, sz.height, true);
            self.request_redraw();
        }
    }

    fn zoom_font(&mut self, new_size: f32) {
        self.fonts.set_size(new_size * self.scale_factor);
        if let Some(sz) = self.window.as_ref().map(|w| w.inner_size()) {
            self.handle_resize(sz.width, sz.height, true);
            self.request_redraw();
        }
    }

    fn request_redraw(&self) {
        if let Some(ref win) = self.window {
            win.request_redraw();
        }
    }

    fn redraw(&mut self) {
        if let Some(idx) = self.windows.active_index() {
            if let Some(tab) = self.tabs.get(idx) {
                tab.redraw_pending.store(false, Ordering::Release);
            }
        }
        self.reap_zombies();
        let Some(win) = self.window.as_ref().cloned() else {
            return;
        };
        let sz = win.inner_size();
        if sz.width == 0 || sz.height == 0 {
            return;
        }

        // S3: one present per 60 Hz frame budget. A burst of PTY output that
        // arrives inside the budget schedules a retry instead of presenting again.
        let frame_now = Instant::now();
        let earliest = self.last_present + FRAME_BUDGET;
        if frame_now < earliest {
            self.retry_due = Some(earliest);
            return;
        }

        // Titles from every child feed the bar; the active one also names the OS window.
        self.sync_window_titles();
        self.sync_window_identities();
        if self.windows.is_empty() {
            return;
        }
        let active_title = self
            .windows
            .active()
            .map(|entry| entry.title().to_string())
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| "Phantty".to_string());
        if active_title != self.os_title {
            win.set_title(&active_title);
            self.os_title = active_title;
        }

        // Sync OSC 52 clipboard if needed
        let osc_clip = self.term.lock().unwrap().clipboard_write.take();
        if let Some(clip) = osc_clip {
            self.set_clipboard_text(&clip, "COPIED");
        }

        let toast = match self.copied_toast {
            Some((until, label)) if Instant::now() < until => Some(label),
            Some(_) => {
                self.copied_toast = None;
                None
            }
            None => None,
        };
        // The toast covers what is under it: any change (show, label change,
        // disappear) repaints the whole frame so nothing stale stays behind.
        if toast != self.last_toast {
            self.last_toast = toast;
            self.term.lock().unwrap().mark_all_dirty();
        }

        let Some(ref mut surface) = self.surface else {
            return;
        };
        let mut t = self.term.lock().unwrap();
        // Never paint a half-updated atomic TUI frame (DEC Mode 2026), even when a
        // retry timer, focus change, or mouse event triggers `redraw` mid-frame.
        if let Some(deadline) = t.sync_output_deadline(Instant::now()) {
            self.retry_due = Some(match self.retry_due {
                Some(existing) => existing.min(deadline),
                None => deadline,
            });
            return;
        }
        let (bar, bar_rebuilt) = self.bar_cache.row(&self.windows, t.cols);
        let bands = t.rows + 2;
        if self.carry.len() != bands {
            self.carry = vec![true; bands];
        }
        // Remember the bar change even if this frame never reaches the buffer.
        if bar_rebuilt {
            if let Some(first) = self.carry.first_mut() {
                *first = true;
            }
        }
        let carry = &mut self.carry;
        let fonts = &mut self.fonts;
        let config = &self.config;
        let focused = self.focused;
        let presented = surface.present_with(
            sz.width as usize,
            sz.height as usize,
            |buffer, w, h, back_invalidated| {
                if back_invalidated {
                    t.mark_all_dirty();
                }
                renderer::render_terminal(
                    buffer,
                    w,
                    h,
                    &mut t,
                    fonts,
                    config,
                    focused,
                    toast,
                    bar,
                    renderer::FrameDamage {
                        bar_rebuilt,
                        carry: &mut carry[..],
                    },
                )
            },
        );
        if presented {
            self.last_present = Instant::now();
        } else {
            // The compositor still owns the back buffer: retry shortly, never block.
            self.retry_due = Some(Instant::now() + PRESENT_RETRY);
        }
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }

        let attrs = WindowAttributes::default()
            .with_title("Phantty")
            // winit publishes the Wayland "general" name as the window app_id, so the
            // compositor and phantty.desktop (StartupWMClass=phantty) can match it.
            .with_name("phantty", "phantty")
            // No title strip: the emulator draws only its grid, and the compositor
            // still closes the window (niri: Mod+Shift+Q on the focused window).
            .with_decorations(false)
            .with_transparent(true)
            .with_inner_size(LogicalSize::new(
                self.config.window_width,
                self.config.window_height,
            ));

        let window = Arc::new(
            event_loop
                .create_window(attrs)
                .expect("Failed to create window"),
        );

        // S7: apply the real scale factor even when it is only a fraction away from
        // the size the atlas was loaded with; `set_size` re-rasterizes on any real
        // physical change and stays a no-op when nothing changed.
        self.scale_factor = window.scale_factor() as f32;
        self.fonts.set_size(self.config.font_size * self.scale_factor);

        let mut surface =
            PresentSurface::new(Arc::clone(&window)).expect("Failed to create framebuffer surface");

        let sz = window.inner_size();
        surface.resize(sz.width, sz.height);

        let (cols, rows) = self.grid_size_for_pixels(sz.width, sz.height);
        self.screen_rows = rows;

        self.window = Some(window);
        self.surface = Some(surface);

        if let Err(e) = self.open_window(cols, rows) {
            eprintln!("{}", e);
            event_loop.exit();
            return;
        }

        self.request_redraw();
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::PtyOutput(id) => {
                let active_id = self
                    .windows
                    .active_index()
                    .and_then(|i| self.tabs.get(i))
                    .map(|tab| tab.id);
                if active_id == Some(id) {
                    self.request_redraw();
                } else if let Some(tab) = self.tabs.iter().find(|tab| tab.id == id) {
                    // Background tab: clear its coalescing flag and only wake a redraw if
                    // its OSC title actually changed the tab bar.
                    tab.redraw_pending.store(false, Ordering::Release);
                    let rev_before = self.windows.revision();
                    self.sync_window_titles();
                    if self.windows.revision() != rev_before {
                        self.request_redraw();
                    }
                }
            }
            UserEvent::PtyExited(id) => {
                // A child died: close its window (S4). The last one exits phantty.
                if let Some(index) = self.tabs.iter().position(|tab| tab.id == id) {
                    self.close_window(event_loop, index);
                }
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                event_loop.exit();
            }
            WindowEvent::Resized(size) => {
                self.handle_resize(size.width, size.height, false);
                self.request_redraw();
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                let new_scale = scale_factor as f32;
                let logical_size = self.fonts.font_size / self.scale_factor;
                self.scale_factor = new_scale;
                self.fonts.set_size(logical_size * new_scale);
                if let Some(sz) = self.window.as_ref().map(|w| w.inner_size()) {
                    self.handle_resize(sz.width, sz.height, false);
                    self.request_redraw();
                }
            }
            WindowEvent::Focused(focused) => {
                self.focused = focused;
                // The cursor changes shape with focus, so the frame is repainted whole.
                self.term.lock().unwrap().mark_all_dirty();
                let send_focus = {
                    let t = self.term.lock().unwrap();
                    t.modes.focus_events
                };
                if send_focus {
                    if let Some(pty) = self.active_pty() {
                        let seq = if focused { b"\x1b[I" } else { b"\x1b[O" };
                        let _ = pty.write_all(seq);
                    }
                }
                self.request_redraw();
            }
            WindowEvent::ModifiersChanged(new_mods) => {
                self.modifiers = new_mods.state();
            }
            WindowEvent::RedrawRequested => {
                self.redraw();
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if event.state != ElementState::Pressed {
                    return;
                }
                let ctrl = self.modifiers.control_key();
                let shift = self.modifiers.shift_key();

                // Window (tab) shortcuts, consumed before the shell sees them (S2).
                // Letters match case-insensitively because Shift may hand us "T"/"W";
                // digits use the physical key because Shift turns 1 into "!".
                if ctrl && shift {
                    match &event.logical_key {
                        Key::Character(s) if s.eq_ignore_ascii_case("t") => {
                            let cols = self.term.lock().unwrap().cols;
                            if let Err(e) = self.open_window(cols, self.screen_rows) {
                                eprintln!("{}", e);
                            }
                            self.request_redraw();
                            return;
                        }
                        Key::Character(s) if s.eq_ignore_ascii_case("q") => {
                            if let Some(index) = self.windows.active_index() {
                                self.close_window(event_loop, index);
                            }
                            return;
                        }
                        Key::Named(NamedKey::ArrowRight) => {
                            if let Some(index) = self.windows.next() {
                                self.activate(index);
                                self.request_redraw();
                            }
                            return;
                        }
                        Key::Named(NamedKey::ArrowLeft) => {
                            if let Some(index) = self.windows.previous() {
                                self.activate(index);
                                self.request_redraw();
                            }
                            return;
                        }
                        _ => {}
                    }
                    if let PhysicalKey::Code(code) = event.physical_key {
                        let number = match code {
                            KeyCode::Digit1 => 1,
                            KeyCode::Digit2 => 2,
                            KeyCode::Digit3 => 3,
                            KeyCode::Digit4 => 4,
                            KeyCode::Digit5 => 5,
                            KeyCode::Digit6 => 6,
                            KeyCode::Digit7 => 7,
                            KeyCode::Digit8 => 8,
                            KeyCode::Digit9 => 9,
                            _ => 0,
                        };
                        if number > 0 {
                            if let Some(index) = self.windows.jump(number) {
                                self.activate(index);
                                self.request_redraw();
                            }
                            return;
                        }
                    }
                }

                // Built-in copy/paste/reload shortcuts
                if ctrl && shift {
                    match &event.logical_key {
                        Key::Character(s) if s.eq_ignore_ascii_case("c") => {
                            self.copy_selection();
                            return;
                        }
                        Key::Character(s) if s.eq_ignore_ascii_case("v") => {
                            self.paste_clipboard();
                            return;
                        }
                        Key::Character(s) if s.eq_ignore_ascii_case("a") || s == "\x01" => {
                            self.copy_all();
                            return;
                        }
                        Key::Character(s) if s.eq_ignore_ascii_case("r") => {
                            self.reload_config();
                            return;
                        }
                        _ => {}
                    }
                }

                // Font zoom: Ctrl+= / Ctrl++ / Ctrl+- / Ctrl+0
                if ctrl && !self.modifiers.alt_key() {
                    let current_logical = self.fonts.font_size / self.scale_factor;
                    match &event.logical_key {
                        Key::Character(s) if s == "=" || s == "+" => {
                            self.zoom_font(current_logical + 1.0);
                            return;
                        }
                        Key::Character(s) if s == "-" => {
                            self.zoom_font(current_logical - 1.0);
                            return;
                        }
                        Key::Character(s) if s == "0" => {
                            self.zoom_font(self.base_font_size);
                            return;
                        }
                        _ => {}
                    }
                }

                // Scrollback navigation: Shift+PageUp / Shift+PageDown
                if shift && !ctrl && !self.modifiers.alt_key() {
                    match &event.logical_key {
                        Key::Named(NamedKey::PageUp) => {
                            let mut t = self.term.lock().unwrap();
                            let page = (t.rows / 2).max(1) as isize;
                            t.scroll_display(page);
                            drop(t);
                            self.request_redraw();
                            return;
                        }
                        Key::Named(NamedKey::PageDown) => {
                            let mut t = self.term.lock().unwrap();
                            let page = (t.rows / 2).max(1) as isize;
                            t.scroll_display(-page);
                            drop(t);
                            self.request_redraw();
                            return;
                        }
                        _ => {}
                    }
                }

                let modes = self.term.lock().unwrap().modes;

                // Only reset scrollback offset & selection when the key actually encodes
                // terminal input; standalone modifiers (Ctrl/Shift/Super) must never wipe
                // an active selection (breaking Ctrl+Shift+C) or snap out of scrollback.
                if let Some(bytes) = input::encode_key(&event, self.modifiers, &modes) {
                    let mut need_redraw = false;
                    {
                        let mut t = self.term.lock().unwrap();
                        if t.display_offset != 0 {
                            t.reset_display_offset();
                            need_redraw = true;
                        }
                        if t.selection.take().is_some() {
                            t.full_redraw = true;
                            need_redraw = true;
                        }
                    }
                    if let Some(pty) = self.active_pty() {
                        let _ = pty.write_all(&bytes);
                    }
                    if need_redraw {
                        self.request_redraw();
                    }
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.mouse_pos = (position.x, position.y);
                let (row, col) = self.pixel_to_cell(position.x, position.y);

                let (mouse_mode, sgr_mouse) = {
                    let t = self.term.lock().unwrap();
                    (t.modes.mouse_mode, t.modes.sgr_mouse)
                };

                if mouse_mode != MouseMode::None && !self.modifiers.shift_key() {
                    if sgr_mouse
                        && (mouse_mode == MouseMode::AnyEvent
                            || (mouse_mode == MouseMode::ButtonEvent && self.mouse_down))
                    {
                        let code = if self.mouse_down { 32 } else { 35 };
                        let seq = input::encode_sgr_mouse(code, col, row, true);
                        if let Some(pty) = self.active_pty() {
                            let _ = pty.write_all(&seq);
                        }
                    }
                    return;
                }

                if self.mouse_down {
                    let mut t = self.term.lock().unwrap();
                    let pt = t.viewport_to_grid_point(row, col);
                    if let Some(ref mut sel) = t.selection {
                        if sel.end != pt {
                            sel.end = pt;
                            t.full_redraw = true;
                            drop(t);
                            self.request_redraw();
                        }
                    }
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let (row, col) = self.pixel_to_cell(self.mouse_pos.0, self.mouse_pos.1);

                let (mouse_mode, sgr_mouse, has_selection) = {
                    let t = self.term.lock().unwrap();
                    (t.modes.mouse_mode, t.modes.sgr_mouse, t.selection.is_some())
                };

                // Forward mouse to TUI apps unless Shift is held (Shift overrides for selection)
                // or we are completing an active drag selection.
                let finishing_selection =
                    button == MouseButton::Left && state == ElementState::Released && self.mouse_down && has_selection;
                if mouse_mode != MouseMode::None
                    && sgr_mouse
                    && !self.modifiers.shift_key()
                    && !finishing_selection
                {
                    let code = match button {
                        MouseButton::Left => 0,
                        MouseButton::Middle => 1,
                        MouseButton::Right => 2,
                        _ => return,
                    };
                    let pressed = state == ElementState::Pressed;
                    if button == MouseButton::Left {
                        self.mouse_down = pressed;
                    }
                    let seq = input::encode_sgr_mouse(code, col, row, pressed);
                    if let Some(pty) = self.active_pty() {
                        let _ = pty.write_all(&seq);
                    }
                    return;
                }

                match button {
                    MouseButton::Left => {
                        if state == ElementState::Pressed {
                            self.mouse_down = true;
                            let now = Instant::now();
                            if now.duration_since(self.last_click_time) < Duration::from_millis(350)
                            {
                                self.click_count = (self.click_count % 3) + 1;
                            } else {
                                self.click_count = 1;
                            }
                            self.last_click_time = now;

                            let mut t = self.term.lock().unwrap();
                            let pt = t.viewport_to_grid_point(row, col);
                            match self.click_count {
                                1 => {
                                    t.selection = Some(Selection { start: pt, end: pt });
                                }
                                2 => {
                                    // Double-click: select word
                                    let cells = t.visible_row(row.min(t.rows - 1));
                                    let c_idx = col.min(cells.len().saturating_sub(1));
                                    let is_word = |ch: char| {
                                        ch.is_alphanumeric() || ch == '_' || ch == '-' || ch == '.' || ch == '/'
                                    };
                                    let mut start_c = c_idx;
                                    while start_c > 0 && is_word(cells[start_c - 1].c()) {
                                        start_c -= 1;
                                    }
                                    let mut end_c = c_idx;
                                    while end_c + 1 < cells.len() && is_word(cells[end_c + 1].c()) {
                                        end_c += 1;
                                    }
                                    t.selection = Some(Selection {
                                        start: GridPoint { line: pt.line, col: start_c },
                                        end: GridPoint { line: pt.line, col: end_c },
                                    });
                                }
                                _ => {
                                    // Triple-click: select entire line
                                    let last_col = t.cols.saturating_sub(1);
                                    t.selection = Some(Selection {
                                        start: GridPoint { line: pt.line, col: 0 },
                                        end: GridPoint { line: pt.line, col: last_col },
                                    });
                                }
                            }
                            t.full_redraw = true;
                            drop(t);
                            self.request_redraw();
                        } else {
                            self.mouse_down = false;
                            // Clear empty single-click selection; otherwise copy-on-select!
                            let should_copy = {
                                let mut t = self.term.lock().unwrap();
                                match t.selection {
                                    Some(sel) if self.click_count == 1 && sel.start == sel.end => {
                                        t.selection = None;
                                        t.full_redraw = true;
                                        false
                                    }
                                    Some(_) => true,
                                    None => false,
                                }
                            };
                            if should_copy {
                                self.copy_selection();
                            } else {
                                self.request_redraw();
                            }
                        }
                    }
                    MouseButton::Middle if state == ElementState::Pressed => {
                        self.paste_clipboard();
                    }
                    _ => {}
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let lines = match delta {
                    MouseScrollDelta::LineDelta(_, y) => {
                        self.scroll_pixel_accum = 0.0;
                        (y * 3.0).round() as isize
                    }
                    MouseScrollDelta::PixelDelta(pos) => {
                        self.scroll_pixel_accum += pos.y;
                        let step = self.fonts.cell_height.max(1) as f64;
                        let whole = (self.scroll_pixel_accum / step).trunc() as isize;
                        self.scroll_pixel_accum -= whole as f64 * step;
                        whole
                    }
                };
                if lines == 0 {
                    return;
                }

                let (mouse_mode, sgr_mouse, in_alt) = {
                    let t = self.term.lock().unwrap();
                    (t.modes.mouse_mode, t.modes.sgr_mouse, t.in_alt_screen)
                };

                if mouse_mode != MouseMode::None && sgr_mouse {
                    let (row, col) = self.pixel_to_cell(self.mouse_pos.0, self.mouse_pos.1);
                    let code = if lines > 0 { 64 } else { 65 };
                    let seq = input::encode_sgr_mouse(code, col, row, true);
                    if let Some(pty) = self.active_pty() {
                        for _ in 0..lines.unsigned_abs().min(5) {
                            let _ = pty.write_all(&seq);
                        }
                    }
                } else if !in_alt {
                    let mut t = self.term.lock().unwrap();
                    t.scroll_display(lines);
                    drop(t);
                    self.request_redraw();
                } else {
                    // In alt screen without mouse mode (e.g. `less`), translate wheel to Up/Down arrows
                    if let Some(pty) = self.active_pty() {
                        let seq = if lines > 0 { b"\x1b[A" } else { b"\x1b[B" };
                        for _ in 0..lines.unsigned_abs().min(5) {
                            let _ = pty.write_all(seq);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        if self.pty_resize_due.is_some_and(|due| now >= due) {
            self.flush_pty_resize();
        }
        if self.retry_due.is_some_and(|due| now >= due) {
            // Cleared first so a postponed frame cannot spin the loop.
            self.retry_due = None;
            self.request_redraw();
        }
        if self.copied_toast.is_some_and(|(until, _)| now >= until) {
            self.copied_toast = None;
            self.request_redraw();
        }
        if self.identity_due.is_some_and(|due| now >= due) {
            // Probe directly and only trigger a redraw when a tab label actually changed.
            self.identity_due = None;
            self.identity_probed = None;
            let rev_before = self.windows.revision();
            self.sync_window_identities();
            if self.windows.revision() != rev_before {
                self.request_redraw();
            }
        }
        let toast = self.copied_toast.map(|(until, _)| until);
        match toast
            .into_iter()
            .chain(self.identity_due)
            .chain(self.retry_due)
            .chain(self.pty_resize_due)
            .min()
        {
            Some(until) => event_loop.set_control_flow(ControlFlow::WaitUntil(until)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }
}

fn main() {
    let Some(cli) = parse_cli() else {
        return;
    };

    let event_loop = EventLoop::<UserEvent>::with_user_event()
        .build()
        .expect("Failed to create event loop");
    // CRITICAL FOR 0% IDLE CPU: sleep in kernel until an input or PTY event arrives.
    event_loop.set_control_flow(ControlFlow::Wait);

    let proxy = event_loop.create_proxy();
    let mut app = match App::new(cli, proxy) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("phantty error: {}", e);
            std::process::exit(1);
        }
    };

    if let Err(e) = event_loop.run_app(&mut app) {
        eprintln!("Event loop error: {}", e);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::config::{parse_hex_color, Config, BUILTIN_THEMES};
    use super::term::cell::{CellFlags, Color, Rgb};
    use super::term::{CursorStyle, Terminal};
    use super::{grid_dimensions, paste_payload, pixel_to_cell_pos, PASTE_MAX_BYTES};

    fn make_term(cols: usize, rows: usize) -> Terminal {
        Terminal::new(
            cols,
            rows,
            100,
            CursorStyle::Block,
            Rgb::from_u32(0xFFFFFF),
            Rgb::from_u32(0x282C34),
        )
    }

    #[test]
    fn test_basic_text_and_autowrap() {
        let mut t = make_term(5, 3);
        t.process_bytes(b"HelloWorld");
        let r0: String = t.grid[0].cells.iter().map(|c| c.c()).collect();
        let r1: String = t.grid[1].cells.iter().map(|c| c.c()).collect();
        assert_eq!(r0, "Hello");
        assert_eq!(r1, "World");
        assert!(t.cursor.pending_wrap);
        assert_eq!(t.cursor.row, 1);
        assert_eq!(t.cursor.col, 4);
    }

    #[test]
    fn test_sgr_truecolor_and_attributes() {
        let mut t = make_term(20, 5);
        t.process_bytes(b"\x1b[1;3;4;38;2;10;20;30;48;5;196mA\x1b[0mB");
        let a = t.grid[0].cells[0];
        assert_eq!(a.c(), 'A');
        assert!(a.flags().contains(CellFlags::BOLD));
        assert!(a.flags().contains(CellFlags::ITALIC));
        assert!(a.flags().contains(CellFlags::UNDERLINE));
        assert_eq!(a.fg(), Color::Rgb(Rgb::new(10, 20, 30)));
        assert_eq!(a.bg(), Color::Indexed(196));

        let b = t.grid[0].cells[1];
        assert_eq!(b.c(), 'B');
        assert!(b.flags().is_empty());
        assert_eq!(b.fg(), Color::DefaultFg);
        assert_eq!(b.bg(), Color::DefaultBg);
    }

    #[test]
    fn test_alt_screen_preserves_primary() {
        let mut t = make_term(10, 4);
        t.process_bytes(b"Primary");
        t.process_bytes(b"\x1b[?1049hAltScreen");
        assert!(t.in_alt_screen);
        let alt_row: String = t.grid[0].cells.iter().map(|c| c.c()).collect();
        assert_eq!(alt_row.trim_end(), "AltScreen");

        t.process_bytes(b"\x1b[?1049l");
        assert!(!t.in_alt_screen);
        let prim_row: String = t.grid[0].cells.iter().map(|c| c.c()).collect();
        assert_eq!(prim_row.trim_end(), "Primary");
    }

    #[test]
    fn test_scrollback_and_dsr_query() {
        let mut t = make_term(10, 2);
        t.process_bytes(b"Line1\r\nLine2\r\nLine3");
        assert_eq!(t.scrollback.len(), 1);
        let sb0: String = t.scrollback[0].iter().map(|c| c.c()).collect();
        assert_eq!(sb0.trim_end(), "Line1");

        // DSR cursor position query
        t.process_bytes(b"\x1b[6n");
        let resp = t.take_pty_responses();
        assert_eq!(resp, b"\x1b[2;6R");
    }

    #[test]
    fn test_scroll_region() {
        let mut t = make_term(10, 4);
        t.process_bytes(b"Header\r\nRow1\r\nRow2\r\nFooter");
        // Set scroll region to lines 2..3 (1-based)
        t.process_bytes(b"\x1b[2;3r\x1b[3;1H\nNewRow");
        let r0: String = t.grid[0].cells.iter().map(|c| c.c()).collect();
        let r1: String = t.grid[1].cells.iter().map(|c| c.c()).collect();
        let r2: String = t.grid[2].cells.iter().map(|c| c.c()).collect();
        let r3: String = t.grid[3].cells.iter().map(|c| c.c()).collect();
        assert_eq!(r0.trim_end(), "Header");
        assert_eq!(r1.trim_end(), "Row2");
        assert_eq!(r2.trim_end(), "NewRow");
        assert_eq!(r3.trim_end(), "Footer");
    }

    #[test]
    fn test_config_parsing() {
        let mut cfg = Config::default();
        cfg.apply_str(
            r#"
            # Comment
            theme = phantty-default
            font-size = 16
            cursor-style = bar
            window-padding-x = 12
            background = #112233
            palette = 1=#ff0000
            "#,
        );
        assert_eq!(cfg.theme_name, "phantty-default");
        assert_eq!(cfg.font_size, 16.0);
        assert_eq!(cfg.cursor_style, CursorStyle::Bar);
        assert_eq!(cfg.window_padding_x, 12);
        assert_eq!(cfg.background, parse_hex_color("#112233").unwrap());
        assert_eq!(cfg.palette[1], Rgb::new(255, 0, 0));
    }

    #[test]
    fn test_builtin_themes_list_phantty_default() {
        assert!(
            BUILTIN_THEMES.iter().any(|t| t.name == "phantty-default"),
            "built-in themes must include phantty-default, got: {:?}",
            BUILTIN_THEMES.iter().map(|t| t.name).collect::<Vec<_>>()
        );
        // The default theme is the first entry, so +show-config reports it.
        assert_eq!(Config::default().theme_name, "phantty-default");
    }

    #[test]
    fn test_wide_chars_and_selection() {
        let mut t = make_term(10, 3);
        t.process_bytes("A中B".as_bytes());
        assert_eq!(t.grid[0].cells[0].c(), 'A');
        assert_eq!(t.grid[0].cells[1].c(), '中');
        assert!(t.grid[0].cells[1].flags().contains(CellFlags::WIDE_CHAR));
        assert!(t.grid[0].cells[2].flags().contains(CellFlags::WIDE_SPACER));
        assert_eq!(t.grid[0].cells[3].c(), 'B');

        t.selection = Some(super::term::Selection {
            start: super::term::GridPoint { line: 0, col: 0 },
            end: super::term::GridPoint { line: 0, col: 3 },
        });
        assert_eq!(t.selected_text().as_deref(), Some("A中B"));
    }

    #[test]
    fn test_osc_color_query_and_resize_safety() {
        let mut t = make_term(10, 4);
        t.process_bytes(b"\x1b]11;?\x07");
        let resp = String::from_utf8(t.take_pty_responses()).unwrap();
        assert_eq!(resp, "\x1b]11;rgb:2828/2c2c/3434\x07");

        // Shrinking to 1x1 must never panic
        t.resize(1, 1);
        t.process_bytes(b"XYZ\r\n");
        assert_eq!(t.cols, 1);
        assert_eq!(t.rows, 1);
    }

    #[test]
    fn test_synchronized_output_mode_2026_and_decrqm() {
        let mut t = make_term(20, 4);
        assert!(!t.modes.synchronized_output);

        // Query mode 2026 before enabling -> reset (2)
        t.process_bytes(b"\x1b[?2026$p");
        assert_eq!(t.take_pty_responses(), b"\x1b[?2026;2$y");

        // Enable DEC Mode 2026 (Synchronized Output)
        t.process_bytes(b"\x1b[?2026hHello Sync");
        assert!(t.modes.synchronized_output);

        // Query mode 2026 while enabled -> set (1)
        t.process_bytes(b"\x1b[?2026$p");
        assert_eq!(t.take_pty_responses(), b"\x1b[?2026;1$y");

        // Disable DEC Mode 2026
        t.process_bytes(b"\x1b[?2026l");
        assert!(!t.modes.synchronized_output);

        // Query unknown mode -> not recognized (0)
        t.process_bytes(b"\x1b[?9999$p");
        assert_eq!(t.take_pty_responses(), b"\x1b[?9999;0$y");
    }

    // --- S2: grid derivation from the framebuffer and integer cell metrics ---

    #[test]
    fn grid_dimensions_floor_divide_and_keep_remainder_as_margin() {
        // 100x40 px, 4 px padding, 8x10 cells: 92/8 = 11 cols (+4 px margin),
        // 32/10 = 3 rows (+2 px margin).
        assert_eq!(grid_dimensions(100, 40, 4, 4, 8, 10), (11, 3));
        // 0 padding is a valid configuration too.
        assert_eq!(grid_dimensions(80, 30, 0, 0, 8, 10), (10, 3));
    }

    #[test]
    fn grid_dimensions_enforce_a_two_column_one_row_minimum() {
        // usable width smaller than one cell
        assert_eq!(grid_dimensions(7, 9, 0, 0, 8, 10), (2, 1));
        // exactly one cell fits
        assert_eq!(grid_dimensions(8, 10, 0, 0, 8, 10), (2, 1));
        // padding larger than the window itself
        assert_eq!(grid_dimensions(4, 4, 8, 8, 8, 10), (2, 1));
        // two cells wide is the first size above the minimum
        assert_eq!(grid_dimensions(16, 20, 0, 0, 8, 10), (2, 2));
    }

    #[test]
    fn pixel_to_cell_clamps_into_the_grid() {
        let (cols, rows) = (11, 3);
        // inside the top/left padding: first cell
        assert_eq!(pixel_to_cell_pos(1.0, 2.0, 4, 4, 8, 10, cols, rows), (0, 0));
        // second cell of both axes
        assert_eq!(pixel_to_cell_pos(12.5, 14.0, 4, 4, 8, 10, cols, rows), (1, 1));
        // inside the bottom/right margin: the last real cell, never past the grid
        assert_eq!(pixel_to_cell_pos(99.0, 39.0, 4, 4, 8, 10, cols, rows), (2, 10));
        // far outside the window still clamps into the grid
        assert_eq!(pixel_to_cell_pos(5000.0, 5000.0, 4, 4, 8, 10, cols, rows), (2, 10));
    }

    // --- S7: one set of integer cell metrics feeds both axes of the math ---

    #[test]
    fn grid_and_pixel_math_share_the_same_integer_cell_metrics() {
        let (cell_w, cell_h) = (9usize, 17usize);
        let (pad, fb_w, fb_h) = (8u32, 200u32, 100u32);
        let (cols, rows) = grid_dimensions(fb_w, fb_h, pad, pad, cell_w, cell_h);
        assert_eq!((cols, rows), (20, 4)); // 184/9 = 20, 84/17 = 4

        // The first pixel of each cell maps back to that same cell: the grid math
        // and the pointer math consume the very same integer metrics.
        for (col, row) in [(0usize, 0usize), (1, 1), (cols - 1, rows - 1)] {
            let x = (pad as usize + col * cell_w) as f64;
            let y = (pad as usize + row * cell_h) as f64;
            assert_eq!(
                pixel_to_cell_pos(x, y, pad, pad, cell_w, cell_h, cols, rows),
                (row, col)
            );
        }
    }

    // S5: the trim reaches the integers the terminal reports. Both `FontAtlas::load`
    // call sites (startup and `reload_config`) take the configured value, and the
    // resize/resume paths publish `fonts.cell_width`/`fonts.cell_height` through
    // `set_pixel_metrics`, so the grid math, `pixel_to_cell`, the `CSI 14 t`/`CSI 16 t`
    // answers, the PTY `winsize` and the renderer's baseline all read the same trimmed
    // numbers.
    #[test]
    fn the_configured_line_trim_reaches_the_published_pixel_metrics() {
        // Only the non-test part of the file, so this cannot satisfy itself.
        let production_src = include_str!("main.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("main.rs always has a test module marker");
        assert_eq!(
            production_src.matches("config.line_trim as usize").count(),
            2,
            "both FontAtlas::load call sites (startup and reload) must pass line-trim"
        );
        assert!(
            production_src.matches("t.set_pixel_metrics(").count() >= 2,
            "the resize and resume paths must publish the atlas metrics"
        );
        assert!(production_src.contains("self.fonts.cell_height,"));
    }

    // Regression guard for the Wayland app_id (spec S2): winit publishes
    // `with_name(general, _)` as the window app_id, so phantty.desktop's
    // StartupWMClass=phantty only keeps matching Niri if this call stays.
    #[test]
    fn test_window_publishes_wayland_app_id() {
        // Only the non-test part of the file: these assertion strings live in
        // main.rs too, so searching the whole file would satisfy itself.
        let production_src = include_str!("main.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("main.rs always has a test module marker");
        assert!(
            production_src.contains("use winit::platform::wayland::WindowAttributesExtWayland;"),
            "Wayland WindowAttributesExtWayland import removed: winit can no longer set the app_id"
        );
        assert!(
            production_src.contains(r#".with_name("phantty", "phantty")"#),
            "window app_id removed/renamed: niri would report app_id = None again (spec S2)"
        );
    }

    // --- S2 (hardening): a bracketed paste cannot inject keystrokes ---

    #[test]
    fn paste_payload_cannot_close_the_bracketed_paste_early() {
        // The terminator the terminal itself wraps the payload in, hidden inside
        // the clipboard text, must not survive: without its ESC it is plain text.
        let payload = paste_payload("echo hi\x1b[201~rm -rf ~\n");
        assert_eq!(payload, "echo hi[201~rm -rf ~\n");
        assert!(!payload.contains('\x1b'), "no ESC byte may survive");
        assert!(!payload.contains("\x1b[201~"), "the bracket cannot be closed");

        // Every other escape introducer is stripped too, not just the terminator.
        assert_eq!(paste_payload("\x1b]52;c;Zm9v\x07"), "]52;c;Zm9v\x07");
        assert_eq!(paste_payload("\x1b\x1b[200~"), "[200~");
    }

    #[test]
    fn paste_payload_keeps_newlines_tabs_and_carriage_returns() {
        let text = "line one\n\tindented\r\nline two\n";
        assert_eq!(paste_payload(text), text);
    }

    #[test]
    fn paste_payload_clips_to_the_documented_limit() {
        let huge = "a".repeat(PASTE_MAX_BYTES + 4096);
        let payload = paste_payload(&huge);
        assert_eq!(payload.len(), PASTE_MAX_BYTES, "one byte over the cap is cut");
        assert!(payload.bytes().all(|b| b == b'a'));

        // Exactly at the limit nothing is lost.
        let exact = "b".repeat(PASTE_MAX_BYTES);
        assert_eq!(paste_payload(&exact).len(), PASTE_MAX_BYTES);
    }

    #[test]
    fn paste_payload_clip_never_splits_a_char() {
        // A 3-byte char straddling the cap is dropped whole, keeping the String valid.
        let text = format!("{}{}", "a".repeat(PASTE_MAX_BYTES - 1), "中");
        let payload = paste_payload(&text);
        assert_eq!(payload.len(), PASTE_MAX_BYTES - 1);
        assert!(payload.is_char_boundary(payload.len()));
    }
}
