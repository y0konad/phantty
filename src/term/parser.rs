//! VTE (`vte::Perform`) implementation for full xterm-256color / VT100 / TrueColor support.

use base64::Engine;
use vte::{Params, Perform};

use super::cell::{CellFlags, Color, Rgb};
use super::{CellSpan, CursorStyle, InlineImage, MouseMode, Terminal, MAX_INLINE_IMAGE_BYTES};

impl Perform for Terminal {
    fn print(&mut self, c: char) {
        self.put_char(c);
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            0x07 => {
                // BEL — visual/silent bell (no CPU spin)
            }
            0x08 => {
                // BS (Backspace)
                self.cursor.pending_wrap = false;
                if self.cursor.col > 0 {
                    self.cursor.col -= 1;
                }
            }
            0x09 => {
                // HT (Horizontal Tab)
                self.tab_forward(1);
            }
            0x0A | 0x0B | 0x0C => {
                // LF, VT, FF
                self.linefeed();
                if self.modes.linefeed_new_line {
                    self.cursor.col = 0;
                }
            }
            0x0D => {
                // CR (Carriage Return)
                self.cursor.pending_wrap = false;
                self.cursor.col = 0;
            }
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], _ignore: bool, byte: u8) {
        match (intermediates, byte) {
            // DECSC: Save cursor
            ([], b'7') => self.save_cursor(),
            // DECRC: Restore cursor
            ([], b'8') => self.restore_cursor(),
            // IND: Index (move down 1 line, scroll if at bottom)
            ([], b'D') => self.linefeed(),
            // NEL: Next Line
            ([], b'E') => {
                self.cursor.col = 0;
                self.linefeed();
            }
            // HTS: Horizontal Tab Set
            ([], b'H') => self.set_tab_stop(),
            // RI: Reverse Index
            ([], b'M') => self.reverse_index(),
            // RIS: Full Reset
            ([], b'c') => self.reset(),
            // DECALN: Screen Alignment Pattern (fill with 'E')
            ([b'#'], b'8') => {
                let mut e_cell = super::cell::Cell::default();
                e_cell.set_c('E');
                for row in &mut self.grid {
                    row.clear(e_cell);
                }
                self.cursor.row = 0;
                self.cursor.col = 0;
                self.cursor.pending_wrap = false;
            }
            _ => {}
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], ignore: bool, action: char) {
        if ignore {
            return;
        }

        let first = |default: usize| -> usize {
            params
                .iter()
                .next()
                .and_then(|sub| sub.first().copied())
                .map(|v| if v == 0 { default } else { v as usize })
                .unwrap_or(default)
        };

        let nth = |idx: usize, default: usize| -> usize {
            params
                .iter()
                .nth(idx)
                .and_then(|sub| sub.first().copied())
                .map(|v| if v == 0 { default } else { v as usize })
                .unwrap_or(default)
        };

        let first_raw = |default: u16| -> u16 {
            params
                .iter()
                .next()
                .and_then(|sub| sub.first().copied())
                .unwrap_or(default)
        };

        match (intermediates, action) {
            // ICH: Insert Blank Characters
            ([], '@') => self.insert_blank_chars(first(1)),
            // CUU: Cursor Up
            ([], 'A') => {
                self.cursor.pending_wrap = false;
                self.redraw_in_flight = true;
                let n = first(1);
                let limit = if self.cursor.row >= self.scroll_top {
                    self.scroll_top
                } else {
                    0
                };
                self.cursor.row = self.cursor.row.saturating_sub(n).max(limit);
            }
            // CUD / VPR: Cursor Down
            ([], 'B') | ([], 'e') => {
                self.cursor.pending_wrap = false;
                let n = first(1);
                let limit = if self.cursor.row <= self.scroll_bottom {
                    self.scroll_bottom
                } else {
                    self.rows - 1
                };
                self.cursor.row = (self.cursor.row + n).min(limit);
            }
            // CUF / HPR: Cursor Forward
            ([], 'C') | ([], 'a') => {
                self.cursor.pending_wrap = false;
                self.cursor.col = (self.cursor.col + first(1)).min(self.cols - 1);
            }
            // CUB: Cursor Backward
            ([], 'D') => {
                self.cursor.pending_wrap = false;
                self.cursor.col = self.cursor.col.saturating_sub(first(1));
            }
            // CNL: Cursor Next Line
            ([], 'E') => {
                self.cursor.pending_wrap = false;
                self.cursor.row = (self.cursor.row + first(1)).min(self.rows - 1);
                self.cursor.col = 0;
            }
            // CPL: Cursor Previous Line
            ([], 'F') => {
                self.cursor.pending_wrap = false;
                self.redraw_in_flight = true;
                self.cursor.row = self.cursor.row.saturating_sub(first(1));
                self.cursor.col = 0;
            }
            // CHA / HPA: Cursor Horizontal Absolute
            ([], 'G') | ([], '`') => {
                self.cursor.pending_wrap = false;
                self.cursor.col = first(1).saturating_sub(1).min(self.cols - 1);
            }
            // CUP / HVP: Cursor Position
            ([], 'H') | ([], 'f') => {
                let row = nth(0, 1);
                let col = nth(1, 1);
                self.redraw_in_flight = true;
                self.set_cursor_pos(row, col);
            }
            // CHT: Cursor Forward Tabulation
            ([], 'I') => self.tab_forward(first(1)),
            // ED: Erase in Display
            ([], 'J') => {
                self.redraw_in_flight = true;
                self.erase_in_display(first_raw(0));
            }
            // EL: Erase in Line
            ([], 'K') => {
                self.redraw_in_flight = true;
                self.erase_in_line(first_raw(0));
            }
            // IL: Insert Lines
            ([], 'L') => self.insert_lines(first(1)),
            // DL: Delete Lines
            ([], 'M') => self.delete_lines(first(1)),
            // DCH: Delete Characters
            ([], 'P') => self.delete_chars(first(1)),
            // SU: Scroll Up
            ([], 'S') => self.scroll_up(first(1)),
            // SD: Scroll Down
            ([], 'T') => self.scroll_down(first(1)),
            // ECH: Erase Characters
            ([], 'X') => self.erase_chars(first(1)),
            // CBT: Cursor Backward Tabulation
            ([], 'Z') => self.tab_backward(first(1)),
            // VPA: Vertical Line Position Absolute
            ([], 'd') => {
                self.cursor.pending_wrap = false;
                let row = first(1).saturating_sub(1);
                if self.modes.origin_mode {
                    self.cursor.row = (self.scroll_top + row).min(self.scroll_bottom);
                } else {
                    self.cursor.row = row.min(self.rows - 1);
                }
            }
            // TBC: Tab Clear
            ([], 'g') => self.clear_tab_stop(first_raw(0)),
            // SM: Set Mode (ANSI)
            ([], 'h') => {
                for param in params.iter() {
                    if let Some(&p) = param.first() {
                        match p {
                            4 => self.modes.insert_mode = true,
                            20 => self.modes.linefeed_new_line = true,
                            _ => {}
                        }
                    }
                }
            }
            // RM: Reset Mode (ANSI)
            ([], 'l') => {
                for param in params.iter() {
                    if let Some(&p) = param.first() {
                        match p {
                            4 => self.modes.insert_mode = false,
                            20 => self.modes.linefeed_new_line = false,
                            _ => {}
                        }
                    }
                }
            }
            // DECSET: Private Set Mode (?...)
            ([b'?'], 'h') => {
                for param in params.iter() {
                    if let Some(&p) = param.first() {
                        self.set_private_mode(p, true);
                    }
                }
            }
            // DECRST: Private Reset Mode (?...)
            ([b'?'], 'l') => {
                for param in params.iter() {
                    if let Some(&p) = param.first() {
                        self.set_private_mode(p, false);
                    }
                }
            }
            // SGR: Select Graphic Rendition
            ([], 'm') => self.handle_sgr(params),
            // DSR: Device Status Report
            ([], 'n') => match first_raw(0) {
                5 => self.pty_responses.extend_from_slice(b"\x1b[0n"),
                6 => {
                    let row = if self.modes.origin_mode {
                        self.cursor.row.saturating_sub(self.scroll_top) + 1
                    } else {
                        self.cursor.row + 1
                    };
                    let col = self.cursor.col + 1;
                    let resp = format!("\x1b[{};{}R", row, col);
                    self.pty_responses.extend_from_slice(resp.as_bytes());
                }
                _ => {}
            },
            // DA1: Primary Device Attributes (VT220 + ANSI color)
            ([], 'c') => {
                if first_raw(0) == 0 {
                    self.pty_responses.extend_from_slice(b"\x1b[?62;22c");
                }
            }
            // DA2: Secondary Device Attributes
            ([b'>'], 'c') => {
                if first_raw(0) == 0 {
                    self.pty_responses.extend_from_slice(b"\x1b[>1;10;0c");
                }
            }
            // Window / text-area size reports (`CSI Ps t`). pi-tui sends `CSI 16 t` to
            // learn the cell size before it emits inline images and scales from the answer.
            ([], 't') => match first_raw(0) {
                // CSI 16 t: cell size in pixels -> CSI 6 ; cell height ; cell width t
                16 => {
                    let m = self.pixel_metrics;
                    if m.cell_known() {
                        let resp = format!("\x1b[6;{};{}t", m.cell_height, m.cell_width);
                        self.pty_responses.extend_from_slice(resp.as_bytes());
                    }
                }
                // CSI 14 t: text area in pixels -> CSI 4 ; height ; width t
                14 => {
                    let m = self.pixel_metrics;
                    if m.viewport_known() {
                        let resp = format!("\x1b[4;{};{}t", m.viewport_height, m.viewport_width);
                        self.pty_responses.extend_from_slice(resp.as_bytes());
                    }
                }
                _ => {}
            },
            // DECRQM: Request DEC Private Mode (CSI ? Ps $ p)
            ([b'?', b'$'], 'p') => {
                let mode = first_raw(0);
                let status = self.query_private_mode(mode);
                let resp = format!("\x1b[?{};{}$y", mode, status);
                self.pty_responses.extend_from_slice(resp.as_bytes());
            }
            // DECSCUSR: Set Cursor Style (CSI Ps SP q)
            ([b' '], 'q') => {
                self.cursor.style = match first_raw(0) {
                    0 | 1 | 2 => CursorStyle::Block,
                    3 | 4 => CursorStyle::Underline,
                    5 | 6 => CursorStyle::Bar,
                    _ => self.cursor.style,
                };
                self.grid[self.cursor.row].dirty = true;
            }
            // DECSTBM: Set Top and Bottom Margins (Scroll Region)
            ([], 'r') => {
                let top = nth(0, 1).saturating_sub(1);
                let bottom = nth(1, self.rows).saturating_sub(1).min(self.rows - 1);
                if top < bottom {
                    self.scroll_top = top;
                    self.scroll_bottom = bottom;
                    self.set_cursor_pos(1, 1);
                }
            }
            // SCOSC: Save Cursor Position
            ([], 's') => self.save_cursor(),
            // SCORC: Restore Cursor Position
            ([], 'u') => self.restore_cursor(),
            // REP: Repeat preceding graphic character (advertised by xterm-256color)
            ([], 'b') => {
                if let Some(ch) = self.last_printed {
                    let count = first(1).min(self.cols.saturating_mul(self.rows));
                    for _ in 0..count {
                        self.put_char(ch);
                    }
                }
            }
            _ => {}
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], bell_terminated: bool) {
        if params.is_empty() {
            return;
        }
        let terminator: &[u8] = if bell_terminated { b"\x07" } else { b"\x1b\\" };
        let cmd = std::str::from_utf8(params[0]).unwrap_or("");

        match cmd {
            // OSC 0 / 2: Set Window Title
            "0" | "2" => {
                if let Some(title_bytes) = params.get(1) {
                    if let Ok(title) = std::str::from_utf8(title_bytes) {
                        self.title = title.to_string();
                        self.title_dirty = true;
                    }
                }
            }
            // OSC 10: Query Foreground Color (used by vim/nvim/lazygit for dark/light detection!)
            "10" => {
                if params.get(1).copied() == Some(b"?") {
                    let c = self.theme_fg;
                    let resp = format!(
                        "\x1b]10;rgb:{:02x}{:02x}/{:02x}{:02x}/{:02x}{:02x}",
                        c.r, c.r, c.g, c.g, c.b, c.b
                    );
                    self.pty_responses.extend_from_slice(resp.as_bytes());
                    self.pty_responses.extend_from_slice(terminator);
                }
            }
            // OSC 11: Query Background Color
            "11" => {
                if params.get(1).copied() == Some(b"?") {
                    let c = self.theme_bg;
                    let resp = format!(
                        "\x1b]11;rgb:{:02x}{:02x}/{:02x}{:02x}/{:02x}{:02x}",
                        c.r, c.r, c.g, c.g, c.b, c.b
                    );
                    self.pty_responses.extend_from_slice(resp.as_bytes());
                    self.pty_responses.extend_from_slice(terminator);
                }
            }
            // OSC 52: Clipboard write (e.g. from tmux / nvim / yazi)
            "52" => {
                if let Some(b64) = params.get(2) {
                    if *b64 != b"?" {
                        if let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(b64) {
                            if let Ok(text) = String::from_utf8(decoded) {
                                self.clipboard_write = Some(text);
                            }
                        }
                    }
                }
            }
            // OSC 1337: iTerm2 proprietary sequences. Only `File=` (inline images) is
            // supported; every other 1337 command is ignored, never answered.
            "1337" => self.osc_1337(params),
            // OSC 133: shell integration marks (A/B/C/D;exit)
            "133" => {
                if let Some(k) = params.get(1).and_then(|p| p.first()).copied() {
                    let code = params
                        .get(2)
                        .and_then(|p| std::str::from_utf8(p).ok())
                        .and_then(|p| p.parse().ok());
                    self.semantic_mark(k, code);
                }
            }
            _ => {}
        }
    }

    fn hook(&mut self, _params: &Params, _intermediates: &[u8], _ignore: bool, _action: char) {}
    fn put(&mut self, _byte: u8) {}
    fn unhook(&mut self) {}
}

/// Ceiling for one OSC payload, in bytes, counted after the `ESC ]` introducer.
///
/// vte buffers the whole OSC string in an unbounded `Vec` (`osc_raw`) until BEL or ST, so
/// an unterminated sequence from a broken or hostile program would grow without bound.
/// The budget leaves room for the largest inline image this terminal accepts (base64 is
/// 4/3 of the raw size) plus its arguments, so a legitimate image still fits while every
/// other OSC is bounded.
pub const MAX_OSC_BYTES: usize = MAX_INLINE_IMAGE_BYTES / 3 * 4 + 64 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum OscState {
    Ground,
    /// An `ESC` was forwarded; the next byte decides whether an OSC starts (`]`).
    Esc,
    /// Inside an OSC string, counting payload bytes against `MAX_OSC_BYTES`.
    Osc,
}

/// Caps an OSC payload before it reaches `vte::Parser`.
///
/// Fed the same byte stream as the APC scanner, it forwards everything except the bytes
/// of an OSC payload past `MAX_OSC_BYTES`: those are dropped until the terminator, which
/// is always forwarded so the parser can leave the OSC state. Nothing is logged per byte.
/// An `ESC` ends the string, exactly like vte's own OSC state, and CAN/SUB cancel it.
pub struct OscLimiter {
    state: OscState,
    kept: usize,
}

impl Default for OscLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl OscLimiter {
    pub fn new() -> Self {
        Self {
            state: OscState::Ground,
            kept: 0,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Forward `bytes` to `out`, dropping an OSC payload past the cap.
    pub fn filter<'a, F>(&mut self, bytes: &'a [u8], mut out: F)
    where
        F: FnMut(&'a [u8]),
    {
        let mut i = 0;
        while i < bytes.len() {
            match self.state {
                OscState::Ground => {
                    let start = i;
                    match bytes[i..].iter().position(|&b| b == 0x1b) {
                        Some(rel) => {
                            i += rel;
                            if i > start {
                                out(&bytes[start..i]);
                            }
                            out(&bytes[i..=i]);
                            self.state = OscState::Esc;
                            i += 1;
                        }
                        None => {
                            out(&bytes[start..]);
                            i = bytes.len();
                        }
                    }
                }
                OscState::Esc => {
                    let b = bytes[i];
                    out(&bytes[i..=i]);
                    i += 1;
                    self.state = match b {
                        b']' => {
                            self.kept = 0;
                            OscState::Osc
                        }
                        0x1b => OscState::Esc,
                        _ => OscState::Ground,
                    };
                }
                OscState::Osc => {
                    match bytes[i] {
                        // BEL terminates; ESC hands the state machine to the escape
                        // state (vte dispatches the OSC there too); CAN/SUB cancel.
                        0x07 | 0x18 | 0x1a => {
                            out(&bytes[i..=i]);
                            self.state = OscState::Ground;
                            i += 1;
                        }
                        0x1b => {
                            out(&bytes[i..=i]);
                            self.state = OscState::Esc;
                            i += 1;
                        }
                        _ => {
                            let start = i;
                            while i < bytes.len()
                                && !matches!(bytes[i], 0x07 | 0x18 | 0x1a | 0x1b)
                            {
                                i += 1;
                            }
                            let budget = MAX_OSC_BYTES.saturating_sub(self.kept);
                            let take = (i - start).min(budget);
                            if take > 0 {
                                out(&bytes[start..start + take]);
                                self.kept += take;
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Parse a `width=` / `height=` argument: an explicit cell count or `auto`. A value that
/// is neither keeps the previous span instead of failing the whole image.
fn parse_cell_span(value: &[u8]) -> CellSpan {
    match std::str::from_utf8(value).ok().and_then(|v| v.parse().ok()) {
        Some(cells) => CellSpan::Cells(cells),
        None => CellSpan::Auto,
    }
}

/// Sniff the mime guess from the magic bytes. PNG is the format pi-tui sends, and the only
/// one this terminal decodes, so anything else keeps `None` for the renderer to reject.
fn sniff_mime(bytes: &[u8]) -> Option<&'static str> {
    const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    if bytes.starts_with(&PNG_MAGIC) {
        Some("image/png")
    } else {
        None
    }
}

impl Terminal {
    /// `OSC 1337` — iTerm2 proprietary commands. Only the `File=` inline-image form is
    /// handled; anything else under this command is ignored, so an unknown 1337 sequence
    /// can never corrupt the grid. Malformed arguments are ignored one by one and a
    /// malformed body drops the whole image: the terminal state stays untouched.
    fn osc_1337(&mut self, params: &[&[u8]]) {
        // vte splits an OSC on ';', so the arguments arrive as separate params and the
        // base64 body sits after the first ':' of the last one. Rejoin them to get the
        // exact `File=<args>:<base64>` shape back.
        let mut joined = Vec::new();
        for (idx, part) in params.iter().skip(1).enumerate() {
            if idx > 0 {
                joined.push(b';');
            }
            joined.extend_from_slice(part);
        }
        let Some(colon) = joined.iter().position(|&b| b == b':') else {
            return;
        };
        let (args, rest) = joined.split_at(colon);
        let payload = &rest[1..];
        let Some(args) = args.strip_prefix(b"File=".as_slice()) else {
            return;
        };

        let mut inline = false;
        let mut name: Option<String> = None;
        let mut width = CellSpan::Auto;
        let mut height = CellSpan::Auto;
        let mut preserve_aspect_ratio = true;
        let mut declared_size: Option<usize> = None;

        // vte records at most 16 OSC params (`MAX_OSC_PARAMS` in vte's parser) and drops the
        // bytes after the 16th field, so 14+ unknown `key=value` fields ahead of the body leave
        // no ':' in the rejoin above and the image is dropped. Documented, not worked around.
        for pair in args.split(|&b| b == b';') {
            let Some(eq) = pair.iter().position(|&b| b == b'=') else {
                continue;
            };
            let (key, value) = pair.split_at(eq);
            let value = &value[1..];
            match key {
                b"inline" => inline = value == b"1",
                b"name" => {
                    name = base64::engine::general_purpose::STANDARD
                        .decode(value)
                        .ok()
                        .and_then(|raw| String::from_utf8(raw).ok())
                }
                b"width" => width = parse_cell_span(value),
                b"height" => height = parse_cell_span(value),
                b"preserveAspectRatio" => preserve_aspect_ratio = value != b"0",
                b"size" => {
                    declared_size = std::str::from_utf8(value).ok().and_then(|v| v.parse().ok())
                }
                // Any other key is ignored: an unknown argument is not an error.
                _ => {}
            }
        }

        // Reject an impossible payload before doing any work: an empty body, a declared
        // size past the limit, or a base64 body too long to decode into the limit.
        if payload.is_empty() {
            return;
        }
        if declared_size.is_some_and(|size| size > MAX_INLINE_IMAGE_BYTES) {
            return;
        }
        if payload.len() / 4 * 3 > MAX_INLINE_IMAGE_BYTES {
            return;
        }
        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(payload) else {
            return;
        };
        if bytes.is_empty() || bytes.len() > MAX_INLINE_IMAGE_BYTES {
            return;
        }
        let mime = sniff_mime(&bytes);

        self.pending_images.push(InlineImage {
            bytes,
            mime,
            inline,
            name,
            width,
            height,
            preserve_aspect_ratio,
            row: self.cursor.row,
            col: self.cursor.col,
        });
    }

    fn set_private_mode(&mut self, mode: u16, enable: bool) {
        match mode {
            // DECCKM: Application Cursor Keys
            1 => self.modes.app_cursor = enable,
            // DECOM: Origin Mode
            6 => {
                self.modes.origin_mode = enable;
                self.set_cursor_pos(1, 1);
            }
            // DECAWM: Auto-Wrap Mode
            7 => self.modes.autowrap = enable,
            // DECTCEM: Text Cursor Enable Mode
            25 => {
                self.cursor.visible = enable;
                // Hiding the cursor typically starts a TUI redraw; showing it finishes one.
                self.redraw_in_flight = !enable;
                self.grid[self.cursor.row].dirty = true;
            }
            // Alternate screen buffer variants
            47 | 1047 => {
                if enable {
                    self.enter_alt_screen(false, true);
                } else {
                    self.leave_alt_screen(false);
                }
            }
            1048 => {
                if enable {
                    self.save_cursor();
                } else {
                    self.restore_cursor();
                }
            }
            1049 => {
                if enable {
                    self.enter_alt_screen(true, true);
                } else {
                    self.leave_alt_screen(true);
                }
            }
            // Mouse reporting modes
            1000 => {
                self.modes.mouse_mode = if enable {
                    MouseMode::Normal
                } else {
                    MouseMode::None
                };
            }
            1002 => {
                self.modes.mouse_mode = if enable {
                    MouseMode::ButtonEvent
                } else {
                    MouseMode::None
                };
            }
            1003 => {
                self.modes.mouse_mode = if enable {
                    MouseMode::AnyEvent
                } else {
                    MouseMode::None
                };
            }
            1004 => self.modes.focus_events = enable,
            1006 => self.modes.sgr_mouse = enable,
            2004 => self.modes.bracketed_paste = enable,
            2026 => {
                if enable && !self.modes.synchronized_output {
                    self.sync_started_at = Some(std::time::Instant::now());
                } else if !enable {
                    self.sync_started_at = None;
                    self.redraw_in_flight = false;
                }
                self.modes.synchronized_output = enable;
            }
            _ => {}
        }
    }

    /// Return DECRPM status for a DEC private mode:
    /// 0 = not recognized, 1 = set, 2 = reset.
    fn query_private_mode(&self, mode: u16) -> u8 {
        let enabled = match mode {
            1 => self.modes.app_cursor,
            6 => self.modes.origin_mode,
            7 => self.modes.autowrap,
            25 => self.cursor.visible,
            47 | 1047 | 1049 => self.in_alt_screen,
            1000 => self.modes.mouse_mode == MouseMode::Normal,
            1002 => self.modes.mouse_mode == MouseMode::ButtonEvent,
            1003 => self.modes.mouse_mode == MouseMode::AnyEvent,
            1004 => self.modes.focus_events,
            1006 => self.modes.sgr_mouse,
            2004 => self.modes.bracketed_paste,
            2026 => self.modes.synchronized_output,
            _ => return 0,
        };
        if enabled { 1 } else { 2 }
    }

    fn handle_sgr(&mut self, params: &Params) {
        if params.is_empty() {
            self.reset_sgr();
            return;
        }

        let mut iter = params.iter();
        while let Some(sub) = iter.next() {
            let code = sub[0];
            match code {
                0 => self.reset_sgr(),
                1 => self.template.insert_flag(CellFlags::BOLD),
                2 => self.template.insert_flag(CellFlags::DIM),
                3 => self.template.insert_flag(CellFlags::ITALIC),
                4 => self.template.insert_flag(CellFlags::UNDERLINE),
                5 | 6 => self.template.insert_flag(CellFlags::BLINK),
                7 => self.template.insert_flag(CellFlags::INVERSE),
                8 => self.template.insert_flag(CellFlags::HIDDEN),
                9 => self.template.insert_flag(CellFlags::STRIKETHROUGH),
                21 | 22 => {
                    self.template.remove_flag(CellFlags::BOLD);
                    self.template.remove_flag(CellFlags::DIM);
                }
                23 => self.template.remove_flag(CellFlags::ITALIC),
                24 => self.template.remove_flag(CellFlags::UNDERLINE),
                25 => self.template.remove_flag(CellFlags::BLINK),
                27 => self.template.remove_flag(CellFlags::INVERSE),
                28 => self.template.remove_flag(CellFlags::HIDDEN),
                29 => self.template.remove_flag(CellFlags::STRIKETHROUGH),
                // Standard foreground 30..=37
                30..=37 => self.template.set_fg(Color::Indexed((code - 30) as u8)),
                // Extended foreground (256-color or 24-bit RGB, both ';' and ':' formats)
                38 => {
                    if let Some(color) = Self::parse_extended_color(sub, &mut iter) {
                        self.template.set_fg(color);
                    }
                }
                39 => self.template.set_fg(Color::DefaultFg),
                // Standard background 40..=47
                40..=47 => self.template.set_bg(Color::Indexed((code - 40) as u8)),
                // Extended background
                48 => {
                    if let Some(color) = Self::parse_extended_color(sub, &mut iter) {
                        self.template.set_bg(color);
                    }
                }
                49 => self.template.set_bg(Color::DefaultBg),
                // Bright foreground 90..=97
                90..=97 => self.template.set_fg(Color::Indexed((code - 90 + 8) as u8)),
                // Bright background 100..=107
                100..=107 => self.template.set_bg(Color::Indexed((code - 100 + 8) as u8)),
                _ => {}
            }
        }
    }

    fn parse_extended_color<'a, I>(sub: &[u16], iter: &mut I) -> Option<Color>
    where
        I: Iterator<Item = &'a [u16]>,
    {
        // Colon-separated subparams: e.g. 38:5:196 or 38:2::r:g:b or 38:2:r:g:b
        if sub.len() > 1 {
            match sub[1] {
                5 if sub.len() >= 3 => return Some(Color::Indexed(sub[2].min(255) as u8)),
                2 if sub.len() >= 6 => {
                    // ITU T.416 format with colorspace id: 38:2:cs:r:g:b
                    return Some(Color::Rgb(Rgb::new(
                        sub[3].min(255) as u8,
                        sub[4].min(255) as u8,
                        sub[5].min(255) as u8,
                    )));
                }
                2 if sub.len() >= 5 => {
                    return Some(Color::Rgb(Rgb::new(
                        sub[2].min(255) as u8,
                        sub[3].min(255) as u8,
                        sub[4].min(255) as u8,
                    )));
                }
                _ => return None,
            }
        }

        // Semicolon-separated params: 38;5;idx or 38;2;r;g;b
        let kind = iter.next()?.first().copied()?;
        match kind {
            5 => {
                let idx = iter.next()?.first().copied()?;
                Some(Color::Indexed(idx.min(255) as u8))
            }
            2 => {
                let r = iter.next()?.first().copied()?.min(255) as u8;
                let g = iter.next()?.first().copied()?.min(255) as u8;
                let b = iter.next()?.first().copied()?.min(255) as u8;
                Some(Color::Rgb(Rgb::new(r, g, b)))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::cell::Rgb;

    fn collect(limiter: &mut OscLimiter, chunks: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for chunk in chunks {
            limiter.filter(chunk, |kept| out.extend_from_slice(kept));
        }
        out
    }

    #[test]
    fn an_unterminated_osc_is_capped_before_vte_buffers_it() {
        let mut t = Terminal::new(
            20,
            4,
            100,
            CursorStyle::Block,
            Rgb::new(255, 255, 255),
            Rgb::new(0, 0, 0),
        );
        let body = "A".repeat(MAX_OSC_BYTES + 4096);
        t.process_bytes(format!("\x1b]0;{body}\x07").as_bytes());

        // The BEL terminator still dispatches, with the payload clipped to the cap.
        assert_eq!(t.title.len(), MAX_OSC_BYTES - 2, "the OSC payload is capped");
        assert!(t.title.ends_with('A'));
    }

    #[test]
    fn osc_cap_recovers_after_st_across_chunk_boundaries() {
        let mut limiter = OscLimiter::new();
        let mut input = Vec::new();
        input.extend_from_slice(b"\x1b]1337;File=");
        input.extend(std::iter::repeat(b'B').take(MAX_OSC_BYTES + 100));
        input.extend_from_slice(b"\x1b\\ok");
        input.extend_from_slice(b"\x1b]0;next\x07");

        // One byte at a time: every ESC / ']' / ST boundary is split.
        let mut out = Vec::new();
        for b in &input {
            limiter.filter(std::slice::from_ref(b), |kept| out.extend_from_slice(kept));
        }

        assert_eq!(
            out.iter().filter(|&&b| b == b'B').count(),
            MAX_OSC_BYTES - b"1337;File=".len()
        );
        assert!(
            out.ends_with(b"\x1b\\ok\x1b]0;next\x07"),
            "the ST is forwarded and parsing resumes after it"
        );
    }

    #[test]
    fn osc_cap_is_per_string_and_bel_terminator_is_kept() {
        let mut limiter = OscLimiter::new();
        let body = vec![b'C'; MAX_OSC_BYTES + 7];
        let out = collect(
            &mut limiter,
            &[b"\x1b]0;", body.as_slice(), b"\x07tail", b"\x1b]1;short\x07"],
        );

        assert_eq!(
            out.iter().filter(|&&b| b == b'C').count(),
            MAX_OSC_BYTES - 2,
            "the '0;' command prefix counts against the cap too"
        );
        assert!(out.ends_with(b"\x07tail\x1b]1;short\x07"));
    }

    #[test]
    fn esc_ends_an_osc_exactly_like_vte() {
        let mut limiter = OscLimiter::new();
        let out = collect(&mut limiter, &[b"\x1b]0;abc\x1b[1m"]);
        assert_eq!(out, b"\x1b]0;abc\x1b[1m");
    }
}
