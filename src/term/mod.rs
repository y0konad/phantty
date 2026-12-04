//! Core terminal state machine, grid, scrollback ring buffer, and selection.

pub mod cell;
pub mod parser;

use std::collections::VecDeque;

use cell::{Cell, CellFlags, Color, Rgb};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorStyle {
    Block,
    Bar,
    Underline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseMode {
    None,
    Normal,      // ?1000
    ButtonEvent, // ?1002
    AnyEvent,    // ?1003
}

#[derive(Debug, Clone, Copy)]
pub struct Cursor {
    pub row: usize,
    pub col: usize,
    pub visible: bool,
    pub pending_wrap: bool,
    pub style: CursorStyle,
}

impl Default for Cursor {
    fn default() -> Self {
        Self {
            row: 0,
            col: 0,
            visible: true,
            pending_wrap: false,
            style: CursorStyle::Block,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct SavedCursor {
    row: usize,
    col: usize,
    template: Cell,
    origin_mode: bool,
    pending_wrap: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct TermModes {
    pub autowrap: bool,
    pub app_cursor: bool,
    pub origin_mode: bool,
    pub bracketed_paste: bool,
    pub focus_events: bool,
    pub mouse_mode: MouseMode,
    pub sgr_mouse: bool,
    pub insert_mode: bool,
    pub linefeed_new_line: bool,
    /// DEC Private Mode 2026: Synchronized Output (atomic frame batching).
    pub synchronized_output: bool,
}

impl Default for TermModes {
    fn default() -> Self {
        Self {
            autowrap: true,
            app_cursor: false,
            origin_mode: false,
            bracketed_paste: false,
            focus_events: false,
            mouse_mode: MouseMode::None,
            sgr_mouse: false,
            insert_mode: false,
            linefeed_new_line: false,
            synchronized_output: false,
        }
    }
}

/// A single row in the active screen with dirty tracking for minimal redraws.
#[derive(Debug, Clone)]
pub struct Row {
    pub cells: Vec<Cell>,
    pub dirty: bool,
}

impl Row {
    pub fn new(cols: usize) -> Self {
        Self {
            cells: vec![Cell::default(); cols],
            dirty: true,
        }
    }

    pub fn clear(&mut self, blank: Cell) {
        self.cells.fill(blank);
        self.dirty = true;
    }
}

/// Point in display coordinates: `line` is 0 at the top of scrollback,
/// increasing downward through the active grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct GridPoint {
    pub line: usize,
    pub col: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub start: GridPoint,
    pub end: GridPoint,
}

impl Selection {
    pub fn ordered(self) -> (GridPoint, GridPoint) {
        if self.start <= self.end {
            (self.start, self.end)
        } else {
            (self.end, self.start)
        }
    }
}

pub struct Terminal {
    pub cols: usize,
    pub rows: usize,
    pub grid: Vec<Row>,
    pub scrollback: VecDeque<Vec<Cell>>,
    pub scrollback_limit: usize,

    alt_grid: Vec<Row>,
    pub in_alt_screen: bool,

    pub cursor: Cursor,
    saved_cursor: Option<SavedCursor>,
    alt_saved_cursor: Option<SavedCursor>,
    main_cursor_backup: Cursor,

    pub template: Cell,
    pub scroll_top: usize,
    pub scroll_bottom: usize,
    tab_stops: Vec<bool>,

    pub modes: TermModes,
    pub display_offset: usize,
    pub selection: Option<Selection>,

    pub title: String,
    pub title_dirty: bool,
    pub full_redraw: bool,

    /// Queued bytes to send back to the PTY (e.g. DSR cursor position, DA1/DA2, OSC 10/11).
    pub pty_responses: Vec<u8>,
    /// Queued clipboard text from OSC 52.
    pub clipboard_write: Option<String>,

    /// Theme foreground/background for OSC 10/11 color queries.
    pub theme_fg: Rgb,
    pub theme_bg: Rgb,

    vte_parser: vte::Parser,
}

impl Terminal {
    pub fn new(
        cols: usize,
        rows: usize,
        scrollback_limit: usize,
        cursor_style: CursorStyle,
        theme_fg: Rgb,
        theme_bg: Rgb,
    ) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let grid = (0..rows).map(|_| Row::new(cols)).collect();
        let alt_grid = (0..rows).map(|_| Row::new(cols)).collect();
        let tab_stops = Self::default_tab_stops(cols);

        let mut cursor = Cursor::default();
        cursor.style = cursor_style;

        Self {
            cols,
            rows,
            grid,
            scrollback: VecDeque::new(),
            scrollback_limit,
            alt_grid,
            in_alt_screen: false,
            cursor,
            saved_cursor: None,
            alt_saved_cursor: None,
            main_cursor_backup: cursor,
            template: Cell::default(),
            scroll_top: 0,
            scroll_bottom: rows - 1,
            tab_stops,
            modes: TermModes::default(),
            display_offset: 0,
            selection: None,
            title: String::from("Phantty"),
            title_dirty: false,
            full_redraw: true,
            pty_responses: Vec::new(),
            clipboard_write: None,
            theme_fg,
            theme_bg,
            vte_parser: vte::Parser::new(),
        }
    }

    fn default_tab_stops(cols: usize) -> Vec<bool> {
        (0..cols).map(|c| c > 0 && c % 8 == 0).collect()
    }

    /// Feed raw bytes from the PTY through the VTE parser.
    pub fn process_bytes(&mut self, bytes: &[u8]) {
        // Temporarily move parser out to satisfy borrow checker cleanly with zero overhead
        let mut parser = std::mem::replace(&mut self.vte_parser, vte::Parser::new());
        parser.advance(self, bytes);
        self.vte_parser = parser;
    }

    /// Drain any pending responses that should be written back to the PTY.
    pub fn take_pty_responses(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pty_responses)
    }

    /// Fetch the cell slice for a visible viewport row `0..self.rows`,
    /// taking `self.display_offset` into account.
    pub fn visible_row(&self, view_row: usize) -> &[Cell] {
        if self.in_alt_screen || self.display_offset == 0 {
            &self.grid[view_row].cells
        } else {
            let sb_len = self.scrollback.len();
            let offset = self.display_offset.min(sb_len);
            let abs_line = sb_len - offset + view_row;
            if abs_line < sb_len {
                &self.scrollback[abs_line]
            } else {
                let grid_row = abs_line - sb_len;
                &self.grid[grid_row.min(self.rows - 1)].cells
            }
        }
    }

    /// Convert a viewport `(row, col)` to an absolute `GridPoint`.
    pub fn viewport_to_grid_point(&self, view_row: usize, col: usize) -> GridPoint {
        let sb_len = if self.in_alt_screen {
            0
        } else {
            self.scrollback.len()
        };
        let offset = if self.in_alt_screen {
            0
        } else {
            self.display_offset.min(sb_len)
        };
        GridPoint {
            line: sb_len - offset + view_row.min(self.rows - 1),
            col: col.min(self.cols - 1),
        }
    }

    /// Scroll viewport up (positive) or down (negative) through scrollback.
    pub fn scroll_display(&mut self, delta: isize) {
        if self.in_alt_screen {
            return;
        }
        let max_offset = self.scrollback.len();
        let new_offset = if delta > 0 {
            self.display_offset.saturating_add(delta as usize).min(max_offset)
        } else {
            self.display_offset.saturating_sub((-delta) as usize)
        };
        if new_offset != self.display_offset {
            self.display_offset = new_offset;
            self.full_redraw = true;
        }
    }

    /// Snap viewport back to the live bottom.
    pub fn reset_display_offset(&mut self) {
        if self.display_offset != 0 {
            self.display_offset = 0;
            self.full_redraw = true;
        }
    }

    /// Check if a viewport `(view_row, col)` is currently selected.
    pub fn is_selected(&self, view_row: usize, col: usize) -> bool {
        let Some(sel) = self.selection else {
            return false;
        };
        let (start, end) = sel.ordered();
        let pt = self.viewport_to_grid_point(view_row, col);
        pt >= start && pt <= end
    }

    /// Extract selected text as a String (trimming trailing spaces on each line).
    pub fn selected_text(&self) -> Option<String> {
        let sel = self.selection?;
        let (start, end) = sel.ordered();
        let sb_len = if self.in_alt_screen {
            0
        } else {
            self.scrollback.len()
        };
        let total = sb_len + self.rows;
        if start.line >= total {
            return None;
        }
        let end_line = end.line.min(total - 1);
        let mut out = String::new();

        for line_idx in start.line..=end_line {
            let cells: &[Cell] = if line_idx < sb_len {
                &self.scrollback[line_idx]
            } else {
                &self.grid[line_idx - sb_len].cells
            };
            let c_start = if line_idx == start.line {
                start.col.min(cells.len())
            } else {
                0
            };
            let c_end = if line_idx == end_line {
                (end.col + 1).min(cells.len())
            } else {
                cells.len()
            };

            let mut line_str = String::new();
            for cell in &cells[c_start..c_end] {
                if !cell.flags.contains(CellFlags::WIDE_SPACER) {
                    line_str.push(cell.c);
                }
            }
            let trimmed = line_str.trim_end_matches(' ');
            out.push_str(trimmed);
            if line_idx < end_line {
                out.push('\n');
            }
        }
        if out.is_empty() {
            None
        } else {
            Some(out)
        }
    }

    /// Resize the terminal grid safely.
    pub fn resize(&mut self, new_cols: usize, new_rows: usize) {
        let new_cols = new_cols.max(1);
        let new_rows = new_rows.max(1);
        if new_cols == self.cols && new_rows == self.rows {
            return;
        }

        let resize_grid = |grid: &mut Vec<Row>, cols: usize, rows: usize| {
            for row in grid.iter_mut() {
                row.cells.resize(cols, Cell::default());
                row.dirty = true;
            }
            if rows > grid.len() {
                for _ in grid.len()..rows {
                    grid.push(Row::new(cols));
                }
            } else if rows < grid.len() {
                grid.truncate(rows);
            }
        };

        resize_grid(&mut self.grid, new_cols, new_rows);
        resize_grid(&mut self.alt_grid, new_cols, new_rows);

        self.cols = new_cols;
        self.rows = new_rows;
        self.scroll_top = 0;
        self.scroll_bottom = new_rows - 1;
        self.cursor.row = self.cursor.row.min(new_rows - 1);
        self.cursor.col = self.cursor.col.min(new_cols - 1);
        self.cursor.pending_wrap = false;
        self.tab_stops = Self::default_tab_stops(new_cols);
        self.selection = None;
        self.full_redraw = true;
    }

    pub fn mark_all_dirty(&mut self) {
        for row in &mut self.grid {
            row.dirty = true;
        }
        self.full_redraw = true;
    }

    // === Internal grid manipulation helpers used by parser.rs ===

    #[inline]
    pub(crate) fn blank_cell(&self) -> Cell {
        Cell::blank_with_bg(self.template.bg)
    }

    /// Clean up wide-char half when overwriting a single cell.
    fn clear_wide_overlap(&mut self, row: usize, col: usize) {
        let flags = self.grid[row].cells[col].flags;
        if flags.contains(CellFlags::WIDE_CHAR) && col + 1 < self.cols {
            self.grid[row].cells[col + 1] = self.blank_cell();
        } else if flags.contains(CellFlags::WIDE_SPACER) && col > 0 {
            self.grid[row].cells[col - 1] = self.blank_cell();
        }
    }

    pub(crate) fn put_char(&mut self, c: char) {
        let width = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if width == 0 {
            // Combining / zero-width characters: ignore gracefully for now
            return;
        }

        if self.cursor.pending_wrap {
            if self.modes.autowrap {
                self.cursor.col = 0;
                self.linefeed();
            }
            self.cursor.pending_wrap = false;
        }

        // If wide char won't fit in the last column, wrap first
        if width == 2 && self.cursor.col + 1 >= self.cols {
            if self.modes.autowrap {
                // Blank the last cell and wrap
                let r = self.cursor.row;
                let col = self.cursor.col;
                self.grid[r].cells[col] = self.blank_cell();
                self.grid[r].dirty = true;
                self.cursor.col = 0;
                self.linefeed();
            } else {
                return;
            }
        }

        let row = self.cursor.row;
        let col = self.cursor.col;

        if self.modes.insert_mode {
            self.insert_blank_chars(width);
        }

        self.clear_wide_overlap(row, col);
        let mut cell = self.template;
        cell.c = c;
        cell.flags.remove(CellFlags::WIDE_CHAR);
        cell.flags.remove(CellFlags::WIDE_SPACER);
        if width == 2 {
            cell.flags.insert(CellFlags::WIDE_CHAR);
        }
        self.grid[row].cells[col] = cell;

        if width == 2 && col + 1 < self.cols {
            self.clear_wide_overlap(row, col + 1);
            let mut spacer = self.template;
            spacer.c = ' ';
            spacer.flags.remove(CellFlags::WIDE_CHAR);
            spacer.flags.insert(CellFlags::WIDE_SPACER);
            self.grid[row].cells[col + 1] = spacer;
        }
        self.grid[row].dirty = true;

        if col + width >= self.cols {
            if self.modes.autowrap {
                self.cursor.col = self.cols - 1;
                self.cursor.pending_wrap = true;
            } else {
                self.cursor.col = self.cols - 1;
            }
        } else {
            self.cursor.col = col + width;
        }
    }

    pub(crate) fn linefeed(&mut self) {
        self.cursor.pending_wrap = false;
        if self.cursor.row == self.scroll_bottom {
            self.scroll_up(1);
        } else if self.cursor.row + 1 < self.rows {
            self.cursor.row += 1;
        }
    }

    pub(crate) fn reverse_index(&mut self) {
        self.cursor.pending_wrap = false;
        if self.cursor.row == self.scroll_top {
            self.scroll_down(1);
        } else if self.cursor.row > 0 {
            self.cursor.row -= 1;
        }
    }

    /// Scroll the active scroll region `[scroll_top..=scroll_bottom]` up by `n` lines.
    pub(crate) fn scroll_up(&mut self, n: usize) {
        let top = self.scroll_top;
        let bottom = self.scroll_bottom;
        if top > bottom || bottom >= self.rows || n == 0 {
            return;
        }
        let region_len = bottom - top + 1;
        let n = n.min(region_len);
        let blank = self.blank_cell();

        let save_to_scrollback =
            !self.in_alt_screen && top == 0 && bottom == self.rows - 1 && self.scrollback_limit > 0;

        for _ in 0..n {
            let mut removed = self.grid.remove(top);
            if save_to_scrollback {
                if self.scrollback.len() >= self.scrollback_limit {
                    self.scrollback.pop_front();
                }
                self.scrollback.push_back(removed.cells);
                if self.display_offset > 0 && self.display_offset < self.scrollback.len() {
                    self.display_offset += 1;
                }
                let mut fresh = Row::new(self.cols);
                fresh.clear(blank);
                self.grid.insert(bottom, fresh);
            } else {
                // Reuse allocation!
                removed.clear(blank);
                self.grid.insert(bottom, removed);
            }
        }

        for r in top..=bottom {
            self.grid[r].dirty = true;
        }
    }

    /// Scroll the active scroll region `[scroll_top..=scroll_bottom]` down by `n` lines.
    pub(crate) fn scroll_down(&mut self, n: usize) {
        let top = self.scroll_top;
        let bottom = self.scroll_bottom;
        if top > bottom || bottom >= self.rows || n == 0 {
            return;
        }
        let region_len = bottom - top + 1;
        let n = n.min(region_len);
        let blank = self.blank_cell();

        for _ in 0..n {
            let mut removed = self.grid.remove(bottom);
            removed.clear(blank);
            self.grid.insert(top, removed);
        }

        for r in top..=bottom {
            self.grid[r].dirty = true;
        }
    }

    pub(crate) fn insert_lines(&mut self, n: usize) {
        if self.cursor.row < self.scroll_top || self.cursor.row > self.scroll_bottom {
            return;
        }
        let saved_top = self.scroll_top;
        self.scroll_top = self.cursor.row;
        self.scroll_down(n);
        self.scroll_top = saved_top;
        self.cursor.col = 0;
        self.cursor.pending_wrap = false;
    }

    pub(crate) fn delete_lines(&mut self, n: usize) {
        if self.cursor.row < self.scroll_top || self.cursor.row > self.scroll_bottom {
            return;
        }
        let saved_top = self.scroll_top;
        self.scroll_top = self.cursor.row;
        self.scroll_up(n);
        self.scroll_top = saved_top;
        self.cursor.col = 0;
        self.cursor.pending_wrap = false;
    }

    pub(crate) fn insert_blank_chars(&mut self, n: usize) {
        let row = self.cursor.row;
        let col = self.cursor.col;
        let n = n.min(self.cols - col);
        if n == 0 {
            return;
        }
        let blank = self.blank_cell();
        let cells = &mut self.grid[row].cells;
        cells.copy_within(col..(self.cols - n), col + n);
        cells[col..(col + n)].fill(blank);
        self.grid[row].dirty = true;
    }

    pub(crate) fn delete_chars(&mut self, n: usize) {
        let row = self.cursor.row;
        let col = self.cursor.col;
        let n = n.min(self.cols - col);
        if n == 0 {
            return;
        }
        let blank = self.blank_cell();
        let cells = &mut self.grid[row].cells;
        cells.copy_within((col + n)..self.cols, col);
        cells[(self.cols - n)..self.cols].fill(blank);
        self.grid[row].dirty = true;
    }

    pub(crate) fn erase_chars(&mut self, n: usize) {
        let row = self.cursor.row;
        let col = self.cursor.col;
        let end = (col + n).min(self.cols);
        let blank = self.blank_cell();
        self.grid[row].cells[col..end].fill(blank);
        self.grid[row].dirty = true;
    }

    pub(crate) fn erase_in_line(&mut self, mode: u16) {
        let row = self.cursor.row;
        let col = self.cursor.col;
        let blank = self.blank_cell();
        match mode {
            0 => self.grid[row].cells[col..self.cols].fill(blank),
            1 => self.grid[row].cells[0..=col.min(self.cols - 1)].fill(blank),
            2 => self.grid[row].cells.fill(blank),
            _ => return,
        }
        self.grid[row].dirty = true;
    }

    pub(crate) fn erase_in_display(&mut self, mode: u16) {
        let blank = self.blank_cell();
        match mode {
            0 => {
                // Cursor to end of display
                self.erase_in_line(0);
                for r in (self.cursor.row + 1)..self.rows {
                    self.grid[r].clear(blank);
                }
            }
            1 => {
                // Start of display to cursor
                for r in 0..self.cursor.row {
                    self.grid[r].clear(blank);
                }
                self.erase_in_line(1);
            }
            2 => {
                // Entire display
                for r in 0..self.rows {
                    self.grid[r].clear(blank);
                }
            }
            3 => {
                // Clear scrollback buffer (xterm extension)
                self.scrollback.clear();
                self.display_offset = 0;
                self.full_redraw = true;
            }
            _ => {}
        }
    }

    pub(crate) fn save_cursor(&mut self) {
        let sc = SavedCursor {
            row: self.cursor.row,
            col: self.cursor.col,
            template: self.template,
            origin_mode: self.modes.origin_mode,
            pending_wrap: self.cursor.pending_wrap,
        };
        if self.in_alt_screen {
            self.alt_saved_cursor = Some(sc);
        } else {
            self.saved_cursor = Some(sc);
        }
    }

    pub(crate) fn restore_cursor(&mut self) {
        let sc = if self.in_alt_screen {
            self.alt_saved_cursor
        } else {
            self.saved_cursor
        };
        if let Some(sc) = sc {
            self.cursor.row = sc.row.min(self.rows - 1);
            self.cursor.col = sc.col.min(self.cols - 1);
            self.template = sc.template;
            self.modes.origin_mode = sc.origin_mode;
            self.cursor.pending_wrap = sc.pending_wrap;
        }
    }

    pub(crate) fn enter_alt_screen(&mut self, save_cursor: bool, clear: bool) {
        if self.in_alt_screen {
            return;
        }
        if save_cursor {
            self.save_cursor();
        }
        self.main_cursor_backup = self.cursor;
        std::mem::swap(&mut self.grid, &mut self.alt_grid);
        self.in_alt_screen = true;
        self.display_offset = 0;
        self.selection = None;
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
        if clear {
            let blank = Cell::default();
            for row in &mut self.grid {
                row.clear(blank);
            }
            self.cursor.row = 0;
            self.cursor.col = 0;
            self.cursor.pending_wrap = false;
        }
        self.mark_all_dirty();
    }

    pub(crate) fn leave_alt_screen(&mut self, restore_cursor: bool) {
        if !self.in_alt_screen {
            return;
        }
        std::mem::swap(&mut self.grid, &mut self.alt_grid);
        self.in_alt_screen = false;
        self.selection = None;
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
        self.cursor = self.main_cursor_backup;
        if restore_cursor {
            self.restore_cursor();
        }
        self.mark_all_dirty();
    }

    pub(crate) fn tab_forward(&mut self, count: usize) {
        self.cursor.pending_wrap = false;
        for _ in 0..count {
            let mut next = self.cursor.col + 1;
            while next < self.cols && !self.tab_stops[next] {
                next += 1;
            }
            self.cursor.col = next.min(self.cols - 1);
        }
    }

    pub(crate) fn tab_backward(&mut self, count: usize) {
        self.cursor.pending_wrap = false;
        for _ in 0..count {
            if self.cursor.col == 0 {
                break;
            }
            let mut prev = self.cursor.col - 1;
            while prev > 0 && !self.tab_stops[prev] {
                prev -= 1;
            }
            self.cursor.col = prev;
        }
    }

    pub(crate) fn set_tab_stop(&mut self) {
        if self.cursor.col < self.tab_stops.len() {
            self.tab_stops[self.cursor.col] = true;
        }
    }

    pub(crate) fn clear_tab_stop(&mut self, mode: u16) {
        match mode {
            0 => {
                if self.cursor.col < self.tab_stops.len() {
                    self.tab_stops[self.cursor.col] = false;
                }
            }
            3 => self.tab_stops.fill(false),
            _ => {}
        }
    }

    pub(crate) fn reset(&mut self) {
        if self.in_alt_screen {
            self.leave_alt_screen(false);
        }
        self.template = Cell::default();
        self.modes = TermModes::default();
        self.cursor.row = 0;
        self.cursor.col = 0;
        self.cursor.visible = true;
        self.cursor.pending_wrap = false;
        self.saved_cursor = None;
        self.alt_saved_cursor = None;
        self.scroll_top = 0;
        self.scroll_bottom = self.rows - 1;
        self.tab_stops = Self::default_tab_stops(self.cols);
        self.display_offset = 0;
        self.selection = None;
        for row in &mut self.grid {
            row.clear(Cell::default());
        }
        self.full_redraw = true;
    }

    pub(crate) fn set_cursor_pos(&mut self, row_1based: usize, col_1based: usize) {
        self.cursor.pending_wrap = false;
        let row = row_1based.saturating_sub(1);
        let col = col_1based.saturating_sub(1);
        if self.modes.origin_mode {
            self.cursor.row = (self.scroll_top + row).min(self.scroll_bottom);
        } else {
            self.cursor.row = row.min(self.rows - 1);
        }
        self.cursor.col = col.min(self.cols - 1);
    }

    pub(crate) fn reset_sgr(&mut self) {
        self.template.fg = Color::DefaultFg;
        self.template.bg = Color::DefaultBg;
        self.template.flags = CellFlags::NONE;
    }
}
