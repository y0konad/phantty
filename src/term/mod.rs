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

/// Fit a cell vector to `cols` (truncating right / filling right) and repair any
/// wide-glyph half that the cut orphaned (S3).
fn fit_cells(cells: &mut Vec<Cell>, cols: usize) {
    cells.resize(cols, Cell::default());
    repair_wide_boundary(cells);
}

/// A row continues into the next one when its last cell carries the wrap marker.
fn row_is_wrapped(cells: &[Cell]) -> bool {
    cells
        .last()
        .is_some_and(|cell| cell.flags.contains(CellFlags::WRAPLINE))
}

/// Mark (or unmark) a row as continuing into the next one (soft wrap).
fn set_row_wrapped(cells: &mut [Cell], wrapped: bool) {
    let Some(last) = cells.last_mut() else {
        return;
    };
    if wrapped {
        last.flags.insert(CellFlags::WRAPLINE);
    } else {
        last.flags.remove(CellFlags::WRAPLINE);
    }
}

/// Drop the trailing blank cells of a logical line: they carry no content and would
/// otherwise inflate the row count when the line is re-split at a narrower width.
fn trim_line_tail(cells: &mut Vec<Cell>) {
    while cells.last().is_some_and(|cell| *cell == Cell::default()) {
        cells.pop();
    }
}

/// A row may not end with a `WIDE_CHAR` whose spacer was truncated, and a
/// trailing `WIDE_SPACER` must keep its lead immediately to its left (S3).
fn repair_wide_boundary(cells: &mut [Cell]) {
    let Some(last) = cells.len().checked_sub(1) else {
        return;
    };
    if cells[last].flags.contains(CellFlags::WIDE_CHAR) {
        cells[last] = Cell::default();
    } else if cells[last].flags.contains(CellFlags::WIDE_SPACER) {
        let has_lead = last > 0 && cells[last - 1].flags.contains(CellFlags::WIDE_CHAR);
        if !has_lead {
            cells[last] = Cell::default();
        }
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
        let cols_changed = new_cols != self.cols;
        let old_rows = self.rows;

        // S8/S12: a column change reflows the primary screen wherever it lives. While the
        // alternate screen owns the display, the primary grid is the hidden `alt_grid`,
        // so that one reflows (with its backed-up cursor) and the visible alternate grid
        // stays on the truncate/fill path below. S5: a vertical-only change moves whole
        // lines between the grid and scrollback so text survives shrink-then-grow.
        if cols_changed {
            if self.in_alt_screen {
                // The primary grid is reflowed exactly once, here; the vertical
                // push/pull accounting is part of that pass, never run on top of it.
                Self::reflow_screen(
                    &mut self.scrollback,
                    self.scrollback_limit,
                    &mut self.alt_grid,
                    &mut self.main_cursor_backup,
                    new_cols,
                    new_rows,
                );
            } else {
                Self::reflow_screen(
                    &mut self.scrollback,
                    self.scrollback_limit,
                    &mut self.grid,
                    &mut self.cursor,
                    new_cols,
                    new_rows,
                );
            }
        } else if new_rows < old_rows {
            let removed = old_rows - new_rows;
            // Push only as many top lines as the cursor needs to stay visible; the
            // rest come off the bottom, so nothing above the cursor is lost.
            let push = if self.in_alt_screen || self.scrollback_limit == 0 {
                0
            } else {
                removed.min((self.cursor.row + 1).saturating_sub(new_rows))
            };
            if push > 0 {
                let pushed = self.grid.drain(0..push).map(|row| row.cells);
                for mut cells in pushed {
                    fit_cells(&mut cells, new_cols);
                    if self.scrollback.len() >= self.scrollback_limit {
                        self.scrollback.pop_front();
                    }
                    self.scrollback.push_back(cells);
                }
                self.cursor.row = self.cursor.row.saturating_sub(push);
            }
            self.grid.truncate(new_rows);
        } else if new_rows > old_rows {
            let want = new_rows - old_rows;
            let take = if self.in_alt_screen {
                0
            } else {
                want.min(self.scrollback.len())
            };
            if take > 0 {
                let mut pulled: Vec<Row> = Vec::with_capacity(take);
                for _ in 0..take {
                    let Some(mut cells) = self.scrollback.pop_back() else {
                        break;
                    };
                    fit_cells(&mut cells, new_cols);
                    pulled.push(Row {
                        cells,
                        dirty: true,
                    });
                }
                pulled.reverse();
                pulled.append(&mut self.grid);
                self.grid = pulled;
                self.cursor.row += take;
            }
            for _ in self.grid.len()..new_rows {
                self.grid.push(Row::new(new_cols));
            }
        }

        // S3/S8: whichever grid did not reflow is fitted by truncate/fill. The reflowed
        // screen already has exactly `new_rows` rows of `new_cols` cells, so for it this
        // pass is a no-op; the alternate buffer is never reflowed.
        for grid in [&mut self.grid, &mut self.alt_grid] {
            if new_rows > grid.len() {
                for _ in grid.len()..new_rows {
                    grid.push(Row::new(new_cols));
                }
            } else {
                grid.truncate(new_rows);
            }
            for row in grid.iter_mut() {
                fit_cells(&mut row.cells, new_cols);
                row.dirty = true;
            }
        }

        self.cols = new_cols;
        self.rows = new_rows;

        // S6: the DECSTBM region is reset only when it no longer fits.
        if self.scroll_top > self.scroll_bottom
            || self.scroll_top >= new_rows
            || self.scroll_bottom >= new_rows
        {
            self.scroll_top = 0;
            self.scroll_bottom = new_rows - 1;
        }

        // S4: the cursor and every saved cursor stay inside the new grid, so
        // leaving the alternate screen can never place the cursor off-grid.
        self.cursor.row = self.cursor.row.min(new_rows - 1);
        self.cursor.col = self.cursor.col.min(new_cols - 1);
        self.cursor.pending_wrap = false;
        self.main_cursor_backup.row = self.main_cursor_backup.row.min(new_rows - 1);
        self.main_cursor_backup.col = self.main_cursor_backup.col.min(new_cols - 1);
        self.main_cursor_backup.pending_wrap = false;
        for saved in [
            self.saved_cursor.as_mut(),
            self.alt_saved_cursor.as_mut(),
        ]
        .into_iter()
        .flatten()
        {
            saved.row = saved.row.min(new_rows - 1);
            saved.col = saved.col.min(new_cols - 1);
            saved.pending_wrap = false;
        }
        // S4: never leave the viewport pointing at scrollback that is gone.
        self.display_offset = self.display_offset.min(self.scrollback.len());

        // S6: tab stops follow the new width, keeping every stop still in range and
        // restoring the default 8-column rhythm at the columns that are new.
        if new_cols < self.tab_stops.len() {
            self.tab_stops.truncate(new_cols);
        } else if new_cols > self.tab_stops.len() {
            let known = self.tab_stops.len();
            self.tab_stops
                .extend((known..new_cols).map(|c| c > 0 && c % 8 == 0));
        }

        // S6: a column change invalidates the selection; a vertical-only resize keeps
        // it and clamps it into the new line and column ranges.
        if cols_changed {
            self.selection = None;
        } else if let Some(sel) = self.selection.as_mut() {
            let total = self.scrollback.len() + new_rows;
            for point in [&mut sel.start, &mut sel.end] {
                point.line = point.line.min(total - 1);
                point.col = point.col.min(new_cols - 1);
            }
        }

        self.full_redraw = true;
    }

    pub fn mark_all_dirty(&mut self) {
        for row in &mut self.grid {
            row.dirty = true;
        }
        self.full_redraw = true;
    }

    // === S8/S12: primary-screen reflow ===

    /// Reflow a primary screen at `new_cols`: its grid plus the shared scrollback.
    ///
    /// Rows whose predecessor carries the soft-wrap marker are joined into one logical
    /// line and re-split at the new width, the marker moving to every produced row but
    /// the last of its line. The tail of the document stays on screen so the view does
    /// not jump, the overflow goes back into scrollback in order, and `cursor` keeps its
    /// position on the same text (S11). The grid is passed in because the primary screen
    /// lives in `grid` normally and in `alt_grid` while the alternate screen is active
    /// (S12); the visible alternate buffer itself is never reflowed.
    fn reflow_screen(
        scrollback: &mut VecDeque<Vec<Cell>>,
        scrollback_limit: usize,
        grid: &mut Vec<Row>,
        cursor: &mut Cursor,
        new_cols: usize,
        new_rows: usize,
    ) {
        let new_cols = new_cols.max(1);
        let new_rows = new_rows.max(1);
        let scrollback_len = scrollback.len();
        let cursor_row_abs = scrollback_len + cursor.row;

        // 1. Join the soft-wrapped rows into logical lines, locating the cursor on it.
        let mut lines: Vec<Vec<Cell>> = Vec::with_capacity(scrollback_len + grid.len());
        let mut cursor_line = 0usize;
        let mut cursor_offset = 0usize;
        let mut current: Vec<Cell> = Vec::new();
        {
            let rows = scrollback
                .iter()
                .map(|cells| cells.as_slice())
                .chain(grid.iter().map(|row| row.cells.as_slice()));
            for (idx, cells) in rows.enumerate() {
                let offset_in_line = current.len();
                // The marker is re-derived per produced row, so drop it while copying.
                current.extend(cells.iter().map(|cell| {
                    let mut cell = *cell;
                    cell.flags.remove(CellFlags::WRAPLINE);
                    cell
                }));
                if idx == cursor_row_abs {
                    cursor_line = lines.len();
                    cursor_offset = offset_in_line + cursor.col;
                }
                if !row_is_wrapped(cells) {
                    trim_line_tail(&mut current);
                    lines.push(std::mem::take(&mut current));
                }
            }
        }
        if !current.is_empty() {
            trim_line_tail(&mut current);
            lines.push(current);
        }

        // 2. Re-split every logical line at the new width.
        let mut visual: Vec<Vec<Cell>> = Vec::with_capacity(lines.len() + new_rows);
        let mut cursor_base = 0usize;
        let mut cursor_rows = 0usize;
        for (line_idx, line) in lines.iter().enumerate() {
            let base = visual.len();
            let mut start = 0usize;
            loop {
                let mut end = (start + new_cols).min(line.len());
                // Never split a wide pair: both halves go to the next row instead.
                if end < line.len()
                    && end - start >= 2
                    && line[end - 1].flags.contains(CellFlags::WIDE_CHAR)
                {
                    end -= 1;
                }
                let mut cells: Vec<Cell> = line[start..end].to_vec();
                fit_cells(&mut cells, new_cols);
                visual.push(cells);
                start = end;
                if start >= line.len() {
                    break;
                }
            }
            let rows_in_line = visual.len() - base;
            let last = visual.len() - 1;
            for row in visual[base..last].iter_mut() {
                set_row_wrapped(row, true);
            }
            if line_idx == cursor_line {
                cursor_base = base;
                cursor_rows = rows_in_line;
            }
        }

        // 3. Place the cursor where its logical text ends (S11): never up to
        //    `new_cols - 1` cells past it, which is what a shell prompt with the cursor
        //    resting after the last character must not become.
        let line_len = lines[cursor_line].len();
        let rows_in_line = cursor_rows.max(1);
        let cursor_visual: usize;
        let cursor_col: usize;
        if cursor_offset < line_len {
            // Inside the text: the logical offset names the same cell.
            cursor_visual = cursor_base + cursor_offset / new_cols;
            cursor_col = cursor_offset % new_cols;
        } else {
            // At or past the end of the text: sit right after the last character.
            let end_col = line_len % new_cols;
            if end_col != 0 {
                cursor_visual = cursor_base + rows_in_line - 1;
                cursor_col = end_col;
            } else if cursor_base + rows_in_line < visual.len() {
                // The text fills whole rows and a following row does exist.
                cursor_visual = cursor_base + rows_in_line;
                cursor_col = 0;
            } else {
                // Exactly full with nothing after it: the last cell of the last row.
                cursor_visual = cursor_base + rows_in_line - 1;
                cursor_col = new_cols - 1;
            }
        }

        // 4. Trailing blank rows carry no content: drop them instead of letting them
        //    push real text into scrollback, then keep the tail of the document visible.
        while visual.len() > 1
            && visual.len() - 1 > cursor_visual
            && visual
                .last()
                .is_some_and(|row| row.iter().all(|cell| *cell == Cell::default()))
        {
            visual.pop();
        }
        let total = visual.len();
        let mut start = total.saturating_sub(new_rows);
        if cursor_visual < start {
            start = cursor_visual;
        }

        // 5. Rebuild scrollback (bounded) and grid, and map the cursor back.
        let mut new_scrollback: VecDeque<Vec<Cell>> = VecDeque::new();
        for cells in visual.drain(..start) {
            if scrollback_limit == 0 {
                // Scrollback disabled: the overflow is simply discarded.
                continue;
            }
            if new_scrollback.len() >= scrollback_limit {
                new_scrollback.pop_front();
            }
            new_scrollback.push_back(cells);
        }
        let mut new_grid: Vec<Row> = visual
            .into_iter()
            .map(|cells| Row {
                cells,
                dirty: true,
            })
            .collect();
        while new_grid.len() < new_rows {
            new_grid.push(Row::new(new_cols));
        }
        new_grid.truncate(new_rows);
        *scrollback = new_scrollback;
        *grid = new_grid;
        cursor.row = cursor_visual.saturating_sub(start).min(new_rows - 1);
        cursor.col = cursor_col.min(new_cols - 1);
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
                self.wrap_linefeed();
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
                self.wrap_linefeed();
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

    /// Hard line feed (LF / VT / FF / IND / NEL): the row being left ends the logical
    /// line, so it drops the soft-wrap marker before the cursor moves on (S8).
    pub(crate) fn linefeed(&mut self) {
        let row = self.cursor.row;
        set_row_wrapped(&mut self.grid[row].cells, false);
        self.advance_row();
    }

    /// Autowrap continuation: the row being left continues into the next one, so it
    /// keeps the soft-wrap marker that lets a later reflow join the two rows (S8).
    fn wrap_linefeed(&mut self) {
        let row = self.cursor.row;
        set_row_wrapped(&mut self.grid[row].cells, true);
        self.advance_row();
    }

    /// Move the cursor one row down, scrolling the active region when it is full.
    fn advance_row(&mut self) {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn make_term(cols: usize, rows: usize) -> Terminal {
        make_term_with_limit(cols, rows, 100)
    }

    fn make_term_with_limit(cols: usize, rows: usize, scrollback_limit: usize) -> Terminal {
        Terminal::new(
            cols,
            rows,
            scrollback_limit,
            CursorStyle::Block,
            Rgb::from_u32(0xFFFFFF),
            Rgb::from_u32(0x282C34),
        )
    }

    fn grid_line(t: &Terminal, row: usize) -> String {
        t.grid[row].cells.iter().map(|c| c.c).collect()
    }

    fn scrollback_line(t: &Terminal, row: usize) -> String {
        t.scrollback[row].iter().map(|c| c.c).collect()
    }

    fn row_wrapped(t: &Terminal, row: usize) -> bool {
        row_is_wrapped(&t.grid[row].cells)
    }

    fn scrollback_wrapped(t: &Terminal, row: usize) -> bool {
        row_is_wrapped(&t.scrollback[row])
    }

    fn spacer_cell() -> Cell {
        let mut cell = Cell::default();
        cell.flags.insert(CellFlags::WIDE_SPACER);
        cell
    }

    // --- S8: soft-wrap marker set by autowrap, cleared by a hard newline ---

    #[test]
    fn soft_wrap_marks_wrapped_rows_and_hard_newlines_clear_them() {
        let mut t = make_term(4, 3);
        t.process_bytes(b"abcdefgh");
        assert_eq!(grid_line(&t, 0), "abcd");
        assert!(row_wrapped(&t, 0), "row 0 continues into row 1");
        assert_eq!(grid_line(&t, 1), "efgh");
        assert!(!row_wrapped(&t, 1), "the last written row is not continued");

        // A hard newline ends the logical line, even when an autowrap was pending.
        let mut h = make_term(4, 3);
        h.process_bytes(b"abcd\r\nefgh");
        assert_eq!(grid_line(&h, 0), "abcd");
        assert!(
            !row_wrapped(&h, 0),
            "a hard newline must not look soft-wrapped"
        );
        assert_eq!(grid_line(&h, 1), "efgh");
        assert!(!row_wrapped(&h, 1));

        // A stale marker is cleared when a hard newline later ends that row.
        let mut s = make_term(4, 3);
        s.process_bytes(b"abcdefgh");
        assert!(row_wrapped(&s, 0));
        s.process_bytes(b"\x1b[1;1Hxy\r\n");
        assert!(
            !row_wrapped(&s, 0),
            "rewriting the row ending with a hard newline clears the marker"
        );

        // A real glyph that does not fit in the last column also soft-wraps.
        let mut w = make_term(3, 3);
        w.process_bytes("AB中".as_bytes());
        assert!(
            row_wrapped(&w, 0),
            "the forced wide-glyph wrap is a soft wrap"
        );
    }

    // --- S8: primary-screen reflow on a column change ---

    #[test]
    fn reflow_joins_soft_wrapped_rows_and_round_trips() {
        let mut t = make_term(4, 3);
        t.process_bytes(b"abcdefgh");
        assert_eq!(grid_line(&t, 0), "abcd");
        assert_eq!(grid_line(&t, 1), "efgh");

        // Widen: the two soft-wrapped rows join into one.
        t.resize(8, 3);
        assert_eq!(grid_line(&t, 0).trim_end(), "abcdefgh");
        assert_eq!(grid_line(&t, 1).trim_end(), "");
        assert_eq!((t.cursor.row, t.cursor.col), (0, 7));

        // Narrow back: the same text re-splits identically.
        t.resize(4, 3);
        assert_eq!(grid_line(&t, 0), "abcd");
        assert_eq!(grid_line(&t, 1), "efgh");
        assert!(row_wrapped(&t, 0), "row 0 is a soft-wrapped continuation");
        assert!(!row_wrapped(&t, 1));
        assert_eq!((t.cursor.row, t.cursor.col), (1, 3));
    }

    #[test]
    fn reflow_never_merges_hard_newlines() {
        // Five rows so the cursor row the S11 rule reserves at the end of the exactly
        // filled "efgh" line does not push text out of this grid.
        let mut t = make_term(8, 5);
        t.process_bytes(b"abcd\r\nefgh");

        t.resize(2, 5);
        assert_eq!(grid_line(&t, 0), "ab");
        assert_eq!(grid_line(&t, 1), "cd");
        assert_eq!(grid_line(&t, 2), "ef");
        assert_eq!(grid_line(&t, 3), "gh");
        assert!(row_wrapped(&t, 0), "the inside of a soft-wrapped line");
        assert!(
            !row_wrapped(&t, 1),
            "the hard newline between abcd and efgh must never be joined"
        );
        assert!(row_wrapped(&t, 2));
        assert!(!row_wrapped(&t, 3));

        // Widening again keeps the two hard lines apart.
        t.resize(8, 5);
        assert_eq!(grid_line(&t, 0).trim_end(), "abcd");
        assert_eq!(grid_line(&t, 1).trim_end(), "efgh");
        assert!(!row_wrapped(&t, 0));
        assert!(!row_wrapped(&t, 1));
    }

    #[test]
    fn reflow_joins_scrollback_and_stays_bounded() {
        let mut t = make_term(4, 2);
        t.process_bytes(b"abcdefghij");
        assert_eq!(t.scrollback.len(), 1, "the head of the wrapped line scrolled off");
        assert!(scrollback_wrapped(&t, 0));

        // Widening pulls the scrollback rows back and joins the whole logical line.
        t.resize(8, 2);
        assert!(t.scrollback.is_empty());
        assert_eq!(grid_line(&t, 0).trim_end(), "abcdefgh");
        assert_eq!(grid_line(&t, 1).trim_end(), "ij");
        assert!(row_wrapped(&t, 0));

        // Narrowing re-splits it and puts the overflow back into scrollback, in order.
        t.resize(4, 2);
        assert_eq!(t.scrollback.len(), 1);
        assert_eq!(scrollback_line(&t, 0), "abcd");
        assert!(scrollback_wrapped(&t, 0));
        assert_eq!(grid_line(&t, 0), "efgh");
        assert_eq!(grid_line(&t, 1).trim_end(), "ij");

        // Reflow never grows the scrollback past its limit.
        let mut bounded = make_term_with_limit(4, 2, 1);
        bounded.process_bytes(b"abcdefghij");
        bounded.resize(2, 2);
        assert!(
            bounded.scrollback.len() <= 1,
            "scrollback {} exceeded the configured limit",
            bounded.scrollback.len()
        );

        // A disabled scrollback keeps nothing at all.
        let mut none = make_term_with_limit(4, 2, 0);
        none.process_bytes(b"abcdefghij");
        assert_eq!(none.scrollback.len(), 0);
        none.resize(2, 2);
        assert_eq!(
            none.scrollback.len(),
            0,
            "a zero scrollback limit must keep nothing after reflow"
        );
    }

    #[test]
    fn alt_screen_is_truncated_not_reflowed_on_a_column_change() {
        let mut alt = make_term(6, 2);
        alt.process_bytes(b"\x1b[?1049habcdefgh");
        assert!(alt.in_alt_screen);
        alt.resize(4, 2);
        assert_eq!(
            grid_line(&alt, 0),
            "abcd",
            "the alternate screen is truncated, not reflowed"
        );
        assert_eq!(grid_line(&alt, 1), "gh  ");

        // The very same content on the primary screen does reflow.
        let mut primary = make_term(6, 2);
        primary.process_bytes(b"abcdefgh");
        primary.resize(4, 2);
        assert_eq!(grid_line(&primary, 0), "abcd");
        assert_eq!(grid_line(&primary, 1), "efgh");
    }

    #[test]
    fn reflow_keeps_a_wide_glyph_at_the_new_boundary_whole() {
        // "ABC中" puts the wide pair at columns 3..4 of a 6-column grid, so a naive
        // 4-column chunk would cut the lead from its spacer.
        let mut t = make_term(6, 2);
        t.process_bytes("ABC中".as_bytes());
        t.resize(4, 2);
        assert_eq!(t.grid[0].cells.len(), 4);
        assert_eq!(t.grid[0].cells[3].c, ' ', "no orphaned lead left behind");
        assert!(!t.grid[0].cells[3].flags.contains(CellFlags::WIDE_CHAR));
        assert_eq!(t.grid[1].cells[0].c, '中');
        assert!(t.grid[1].cells[0].flags.contains(CellFlags::WIDE_CHAR));
        assert!(t.grid[1].cells[1].flags.contains(CellFlags::WIDE_SPACER));

        // A pair that exactly fills the last two new columns stays where it is.
        let mut u = make_term(6, 2);
        u.process_bytes("AB中".as_bytes());
        u.resize(4, 2);
        assert_eq!(u.grid[0].cells[2].c, '中');
        assert!(u.grid[0].cells[2].flags.contains(CellFlags::WIDE_CHAR));
        assert!(u.grid[0].cells[3].flags.contains(CellFlags::WIDE_SPACER));

        // Every produced row still obeys the S3 right-edge rule.
        for row in 0..t.rows {
            let cells = &t.grid[row].cells;
            let last = cells.len() - 1;
            assert!(
                !cells[last].flags.contains(CellFlags::WIDE_CHAR),
                "row {row} ends with an orphaned wide lead"
            );
            if cells[last].flags.contains(CellFlags::WIDE_SPACER) {
                assert!(cells[last - 1].flags.contains(CellFlags::WIDE_CHAR));
            }
        }
    }

    // --- S12: a column resize in the alternate screen reflows the hidden primary ---

    #[test]
    fn column_resize_in_the_alt_screen_reflows_the_hidden_primary() {
        let content: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789ABCDEF\r\nnext";

        // The primary screen resized to 10 columns outside the alternate screen is the
        // reference the hidden-primary path has to match.
        let mut plain = make_term(40, 4);
        plain.process_bytes(content);
        plain.resize(10, 4);
        let expected: Vec<String> = (0..4).map(|row| grid_line(&plain, row)).collect();
        let truncated: Vec<String> = {
            // What a plain truncate would leave: the two long rows cut after 10 cells.
            let mut cut = make_term(40, 4);
            cut.process_bytes(content);
            cut.grid
                .iter_mut()
                .map(|row| row.cells.iter().take(10).map(|c| c.c).collect::<String>())
                .collect()
        };
        assert_ne!(expected, truncated, "the reference must differ from a truncation");

        let mut t = make_term(40, 4);
        t.process_bytes(content);
        t.process_bytes(b"\x1b[?1049h");
        t.process_bytes(b"0123456789abcdef"); // the TUI's own full-width line
        t.resize(10, 4);
        // S8 still holds for the visible alternate screen: it truncates, never reflows.
        assert_eq!(grid_line(&t, 0), "0123456789");
        assert_eq!(grid_line(&t, 1).trim_end(), "");

        t.process_bytes(b"\x1b[?1049l");
        let after: Vec<String> = (0..4).map(|row| grid_line(&t, row)).collect();
        assert_eq!(
            after, expected,
            "the hidden primary grid must be reflowed while the alt screen is active"
        );
        assert_ne!(after, truncated, "it must not be a truncated copy");
        // The wrap marker survived, so widening again still joins the logical line.
        assert!(row_wrapped(&t, 0));
    }

    // --- S11: the cursor sits at the end of its logical text after a reflow ---

    #[test]
    fn reflow_puts_the_cursor_at_the_end_of_the_prompt_text() {
        let mut t = make_term(40, 4);
        t.process_bytes(b"user@host:~$ ");
        assert_eq!((t.cursor.row, t.cursor.col), (0, 13));

        t.resize(10, 4);
        assert_eq!(grid_line(&t, 0).trim_end(), "user@host:");
        assert_eq!(grid_line(&t, 1).trim_end(), "~$");
        assert_eq!(
            (t.cursor.row, t.cursor.col),
            (1, 2),
            "the cursor rests at the end of the prompt text, with no gap of blanks"
        );

        // Typing continues right after the text instead of into a gap.
        t.process_bytes(b"l");
        assert_eq!(grid_line(&t, 1).trim_end(), "~$l");
    }

    #[test]
    fn reflow_puts_the_cursor_at_the_end_of_a_long_line() {
        let mut t = make_term(80, 4);
        let line: String = "abcdefghijklmnopqrstuvwxyz".repeat(2) + "abcdefghijklmnopqrstuvw";
        assert_eq!(line.len(), 75);
        t.process_bytes(line.as_bytes());
        assert_eq!((t.cursor.row, t.cursor.col), (0, 75));

        t.resize(20, 4);
        assert_eq!(grid_line(&t, 3).trim_end(), "ijklmnopqrstuvw");
        assert_eq!(t.grid[3].cells.len(), 20, "the last row is padded to the grid width");
        assert_eq!(
            (t.cursor.row, t.cursor.col),
            (3, 15),
            "the cursor sits one past the last character of the reflowed line"
        );
    }

    #[test]
    fn reflow_puts_the_cursor_on_the_last_cell_when_the_text_fills_whole_rows() {
        let mut t = make_term(40, 4);
        t.process_bytes(b"\x1b[4;1Habcdefghij");
        assert_eq!((t.cursor.row, t.cursor.col), (3, 10));

        t.resize(5, 4);
        // 10 cells fill two 5-column rows exactly and no row follows, so the cursor
        // rests on the last cell instead of opening a trailing blank row.
        assert_eq!(grid_line(&t, 2).trim_end(), "abcde");
        assert_eq!(grid_line(&t, 3).trim_end(), "fghij");
        assert_eq!((t.cursor.row, t.cursor.col), (3, 4));
    }

    // --- S3: wide-glyph boundary repair after truncation on the right ---

    #[test]
    fn resize_blanks_wide_char_split_at_right_edge() {
        let mut t = make_term(4, 2);
        t.process_bytes("A中".as_bytes());
        assert!(t.grid[0].cells[1].flags.contains(CellFlags::WIDE_CHAR));
        assert!(t.grid[0].cells[2].flags.contains(CellFlags::WIDE_SPACER));

        // New width 2 would split the wide pair, so reflow (S8) keeps it whole on the
        // next row and this row ends blank.
        t.resize(2, 2);
        assert_eq!(t.grid[0].cells.len(), 2);
        assert_eq!(grid_line(&t, 0), "A ");
        assert_eq!(t.grid[0].cells[1].c, ' ');
        assert!(!t.grid[0].cells[1].flags.contains(CellFlags::WIDE_CHAR));
        assert!(!t.grid[0].cells[1].flags.contains(CellFlags::WIDE_SPACER));
        // The row is a soft-wrapped continuation, so its last cell carries the S8 wrap
        // marker rather than being a pristine default cell.
        assert!(row_wrapped(&t, 0));
        assert_eq!(t.grid[1].cells[0].c, '中');
        assert!(t.grid[1].cells[0].flags.contains(CellFlags::WIDE_CHAR));
        assert!(t.grid[1].cells[1].flags.contains(CellFlags::WIDE_SPACER));
    }

    #[test]
    fn resize_blanks_wide_spacer_without_its_lead() {
        let mut t = make_term(4, 1);
        t.grid[0].cells[2] = spacer_cell();
        t.resize(3, 1);
        assert_eq!(t.grid[0].cells.len(), 3);
        assert_eq!(t.grid[0].cells[2], Cell::default());
        assert!(!t.grid[0].cells[2].flags.contains(CellFlags::WIDE_SPACER));
    }

    #[test]
    fn resize_keeps_wide_char_that_still_fits() {
        let mut t = make_term(6, 1);
        t.process_bytes("中A".as_bytes());
        t.resize(4, 1);
        assert_eq!(t.grid[0].cells.len(), 4);
        assert!(t.grid[0].cells[0].flags.contains(CellFlags::WIDE_CHAR));
        assert!(t.grid[0].cells[1].flags.contains(CellFlags::WIDE_SPACER));
        assert_eq!(t.grid[0].cells[2].c, 'A');
    }

    // --- S4: cursor and saved cursors stay inside the grid ---

    #[test]
    fn resize_clamps_main_cursor_backup_across_alt_screen() {
        let mut t = make_term(10, 5);
        t.process_bytes(b"\x1b[5;10H"); // primary cursor parked bottom-right
        t.process_bytes(b"\x1b[?47h"); // alt screen backs up that cursor
        assert_eq!((t.cursor.row, t.cursor.col), (0, 0));

        t.resize(4, 2);
        t.process_bytes(b"\x1b[?47l"); // leaving the alt screen restores the backup

        assert!(t.cursor.row < t.rows, "restored row {} escaped rows {}", t.cursor.row, t.rows);
        assert!(t.cursor.col < t.cols, "restored col {} escaped cols {}", t.cursor.col, t.cols);
        t.process_bytes("X".as_bytes()); // must not index outside the grid
        assert_eq!(t.grid[t.cursor.row].cells.len(), t.cols);
    }

    #[test]
    fn resize_clamps_cursor_inside_the_grid() {
        let mut t = make_term(10, 5);
        t.process_bytes(b"\x1b[5;10H");
        t.resize(4, 2);
        assert_eq!((t.cursor.row, t.cursor.col), (1, 3));
        t.process_bytes("X".as_bytes());
        assert_eq!(t.grid[1].cells[3].c, 'X');
    }

    // --- S5: a vertical shrink preserves text through scrollback ---

    #[test]
    fn shrink_preserves_lines_in_scrollback_and_grow_restores_them() {
        let mut t = make_term(10, 4);
        t.process_bytes(b"one\r\ntwo\r\nthree\r\nfour");
        assert_eq!((t.cursor.row, t.cursor.col), (3, 4));
        assert!(t.scrollback.is_empty());

        t.resize(10, 2);
        assert_eq!(t.scrollback.len(), 2, "both pushed lines must reach scrollback");
        assert_eq!(scrollback_line(&t, 0).trim_end(), "one");
        assert_eq!(scrollback_line(&t, 1).trim_end(), "two");
        assert_eq!(grid_line(&t, 0).trim_end(), "three");
        assert_eq!(grid_line(&t, 1).trim_end(), "four");
        assert_eq!((t.cursor.row, t.cursor.col), (1, 4), "cursor stays on the same text");

        t.resize(10, 4);
        assert!(t.scrollback.is_empty(), "grow pulls the pushed lines back on screen");
        assert_eq!(grid_line(&t, 0).trim_end(), "one");
        assert_eq!(grid_line(&t, 1).trim_end(), "two");
        assert_eq!(grid_line(&t, 2).trim_end(), "three");
        assert_eq!(grid_line(&t, 3).trim_end(), "four");
        assert_eq!(
            (t.cursor.row, t.cursor.col),
            (3, 4),
            "round-trip keeps the cursor on its line"
        );
    }

    #[test]
    fn grow_pulls_scrollback_back_and_clamps_display_offset() {
        let mut t = make_term(10, 3);
        t.process_bytes(b"L0\r\nL1\r\nL2\r\nL3\r\nL4\r\nL5");
        assert_eq!(t.scrollback.len(), 3);
        t.scroll_display(100);
        assert_eq!(t.display_offset, 3);

        t.resize(10, 6);
        assert!(t.scrollback.is_empty(), "grow consumes scrollback lines");
        assert!(
            t.display_offset <= t.scrollback.len(),
            "display offset clamped to scrollback"
        );
        assert_eq!(t.display_offset, 0);
        assert_eq!(grid_line(&t, 0).trim_end(), "L0");
        assert_eq!(grid_line(&t, 5).trim_end(), "L5");
    }

    // --- S6: resize preserves terminal state ---

    #[test]
    fn resize_keeps_a_scroll_region_that_still_fits() {
        let mut t = make_term(10, 6);
        t.process_bytes(b"\x1b[2;4r");
        assert_eq!((t.scroll_top, t.scroll_bottom), (1, 3));

        t.resize(8, 5);
        assert_eq!(
            (t.scroll_top, t.scroll_bottom),
            (1, 3),
            "a scroll region that still fits must survive the resize"
        );
        t.resize(8, 8);
        assert_eq!((t.scroll_top, t.scroll_bottom), (1, 3));
    }

    #[test]
    fn resize_resets_a_scroll_region_that_no_longer_fits() {
        let mut t = make_term(10, 6);
        t.process_bytes(b"\x1b[4;6r");
        assert_eq!((t.scroll_top, t.scroll_bottom), (3, 5));

        t.resize(10, 3);
        assert_eq!((t.scroll_top, t.scroll_bottom), (0, 2));
    }

    #[test]
    fn resize_keeps_tab_stops_and_follows_the_new_width() {
        let mut t = make_term(20, 3);
        t.process_bytes(b"\x1b[3G\x1bH"); // custom tab stop at column index 2
        assert!(t.tab_stops[2]);

        t.resize(10, 3);
        assert_eq!(t.tab_stops.len(), 10);
        assert!(t.tab_stops[2], "the custom tab stop survived the shrink");

        t.resize(24, 3);
        assert_eq!(t.tab_stops.len(), 24);
        assert!(t.tab_stops[2], "the custom tab stop survived the grow");
    }

    #[test]
    fn resize_keeps_selection_on_vertical_change_only() {
        let mut t = make_term(10, 5);
        t.process_bytes(b"hello\r\nworld");
        t.selection = Some(Selection {
            start: GridPoint { line: 0, col: 0 },
            end: GridPoint { line: 1, col: 3 },
        });

        t.resize(10, 3);
        assert!(
            t.selection.is_some(),
            "a vertical-only resize keeps the selection"
        );

        t.resize(6, 3);
        assert!(
            t.selection.is_none(),
            "a column change drops the selection"
        );
    }

    #[test]
    fn resize_clamps_selection_lines_to_the_new_row_range() {
        let mut t = make_term(10, 5);
        t.process_bytes(b"a\r\nb\r\nc\r\nd\r\ne");
        t.cursor.row = 0;
        t.selection = Some(Selection {
            start: GridPoint { line: 0, col: 0 },
            end: GridPoint { line: 4, col: 0 },
        });

        t.resize(10, 2);
        let sel = t
            .selection
            .expect("the selection survives a vertical-only resize");
        let (start, end) = sel.ordered();
        let total = t.scrollback.len() + t.rows;
        assert!(end.line < total, "selection end {} escaped {} lines", end.line, total);
        assert!(start.line < total);
        assert!(end.col < t.cols);
    }
}
