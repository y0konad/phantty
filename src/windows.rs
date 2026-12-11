//! Browser-style window (tab) model for phantty.
//!
//! Pure decision layer: no I/O, no Wayland, no pty, no terminal state. T2 wires it
//! to the terminals and the renderer, T3 to the input encoder. Everything that can
//! be decided without a compositor (S6) lives here and is unit-tested.
//!
//! T2 wires it to the terminals, the renderer and the input encoder.

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// One window (tab): the title its child published (OSC 0/2, may be empty) and the
/// program name it was started with (may be empty).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowEntry {
    title: String,
    program: String,
}

impl WindowEntry {
    /// The title last published by the child, empty when it never published one.
    pub fn title(&self) -> &str {
        &self.title
    }

    /// The program name the window was started with, empty when unknown.
    pub fn program(&self) -> &str {
        &self.program
    }
}

/// The ordered list of windows plus which one is active (visible).
///
/// Invariant: `active` is a valid index whenever `entries` is non-empty; it is
/// `0` when the model is empty.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Windows {
    entries: Vec<WindowEntry>,
    active: usize,
}

impl Windows {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Index of the active window, `None` when there is none.
    pub fn active_index(&self) -> Option<usize> {
        if self.entries.is_empty() {
            None
        } else {
            Some(self.active)
        }
    }

    /// The active window, `None` when there is none.
    pub fn active(&self) -> Option<&WindowEntry> {
        self.active_index().map(|i| &self.entries[i])
    }

    /// The window at `index`, `None` when out of range.
    #[allow(dead_code)] // public model accessor; the binary only needs `active()`
    pub fn get(&self, index: usize) -> Option<&WindowEntry> {
        self.entries.get(index)
    }

    /// Append a window and focus it (browser behaviour: a new tab becomes the
    /// visible one). Returns its index.
    pub fn push(&mut self, title: impl Into<String>, program: impl Into<String>) -> usize {
        self.entries.push(WindowEntry {
            title: title.into(),
            program: program.into(),
        });
        self.active = self.entries.len() - 1;
        self.active
    }

    /// Update the OSC title of the window at `index` (no-op when out of range).
    pub fn set_title(&mut self, index: usize, title: impl Into<String>) {
        if let Some(entry) = self.entries.get_mut(index) {
            entry.title = title.into();
        }
    }

    /// Close the window at `index` and apply S4's focus rule.
    ///
    /// The neighbour takes focus: the one to the right, except when the closed
    /// window was the last, then the one to the left. Closing a window left of
    /// the active one keeps the same window active (its index shifts down).
    /// Closing the only window leaves the model empty; the caller decides what
    /// to do then (S4: phantty closes after the shell is gone).
    ///
    /// Returns the new active index, or `None` when the model is now empty.
    /// An out-of-range `index` is a no-op that returns the current active index.
    pub fn close(&mut self, index: usize) -> Option<usize> {
        if index >= self.entries.len() {
            return self.active_index();
        }
        self.entries.remove(index);
        if self.entries.is_empty() {
            self.active = 0;
            return None;
        }
        if index < self.active {
            self.active -= 1;
        } else if index == self.active {
            self.active = index.min(self.entries.len() - 1);
        }
        Some(self.active)
    }

    /// Focus the next window, wrapping around. Returns the new active index.
    pub fn next(&mut self) -> Option<usize> {
        if self.entries.is_empty() {
            return None;
        }
        self.active = (self.active + 1) % self.entries.len();
        Some(self.active)
    }

    /// Focus the previous window, wrapping around. Returns the new active index.
    pub fn previous(&mut self) -> Option<usize> {
        if self.entries.is_empty() {
            return None;
        }
        self.active = (self.active + self.entries.len() - 1) % self.entries.len();
        Some(self.active)
    }

    /// Focus the `number`-th window, 1-based (`Ctrl+Shift+1..9`). Out of range is
    /// a no-op. Returns the active index afterwards.
    pub fn jump(&mut self, number: usize) -> Option<usize> {
        if number >= 1 && number <= self.entries.len() {
            self.active = number - 1;
        }
        self.active_index()
    }

    /// Resolve a window's display title (S3): the OSC title when the child
    /// published one, else the program name, else the 1-based index.
    ///
    /// I chose neither an `N:` prefix nor an `N:` suffix: the bar already shows
    /// the order and the active highlight, and S3 says the title *is* what the
    /// child published. The index only appears as the last-resort fallback, as
    /// the bare 1-based number.
    pub fn resolved_title(&self, index: usize) -> Option<String> {
        let entry = self.entries.get(index)?;
        if !entry.title().is_empty() {
            Some(entry.title().to_string())
        } else if !entry.program().is_empty() {
            Some(entry.program().to_string())
        } else {
            Some((index + 1).to_string())
        }
    }

    /// Lay the bar out for a terminal `cols` columns wide (row 0).
    ///
    /// Every tab gets an equal slot of `max(1, cols / len)` columns, so when at
    /// least one column per tab exists all tabs are drawn. When there are fewer
    /// columns than tabs the rule is **clip by scrolling**: each tab keeps a
    /// single column and the visible range is shifted so the active tab is
    /// always on screen (the tabs are not shrunk away, and nothing is hidden
    /// behind the active one).
    pub fn bar_row(&self, cols: usize) -> BarRow {
        let n = self.entries.len();
        if n == 0 || cols == 0 {
            return BarRow::default();
        }
        let slot = (cols / n).max(1);
        let (start, count) = if slot == 1 && n > cols {
            let start = if self.active >= cols {
                self.active + 1 - cols
            } else {
                0
            };
            (start, cols)
        } else {
            (0, n)
        };
        let mut segments = Vec::with_capacity(count);
        for index in start..start + count {
            let title = self.resolved_title(index).unwrap_or_default();
            segments.push(BarSegment {
                text: truncate_to_width(&title, slot),
                width: slot,
                active: index == self.active,
            });
        }
        BarRow { segments }
    }
}

/// One tab's contribution to the bar row: the text to blit, the columns the tab
/// owns (highlight covers all of them), and whether it is the active tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BarSegment {
    pub text: String,
    pub width: usize,
    pub active: bool,
}

/// The bar row as data: segments left to right. The renderer only blits them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BarRow {
    pub segments: Vec<BarSegment>,
}

impl BarRow {
    /// Total columns the row occupies (never more than the terminal width).
    pub fn width(&self) -> usize {
        self.segments.iter().map(|s| s.width).sum()
    }
}

/// Map a screen row (0 = the bar) to the visible window's row, for a terminal of
/// `rows` rows total. `None` for the bar row and for rows outside the screen.
///
/// This is the single place both the renderer and the input routing use.
pub fn window_row(screen_row: usize, rows: usize) -> Option<usize> {
    if screen_row >= 1 && screen_row < rows {
        Some(screen_row - 1)
    } else {
        None
    }
}

/// Inverse of [`window_row`]: map a visible window row back to its screen row.
/// `None` when the window row does not fit on a `rows`-row screen.
///
/// The renderer/input path only needs the forward mapping; this inverse exists so
/// S6's row mapping is complete and testable in both directions.
#[allow(dead_code)]
pub fn screen_row(window_row: usize, rows: usize) -> Option<usize> {
    let screen = window_row + 1;
    if screen < rows {
        Some(screen)
    } else {
        None
    }
}

/// Text width in terminal columns.
fn display_width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

/// Truncate `text` to at most `width` columns, appending `…` when it does not
/// fit. Never splits a character: a title can be any script, so this counts
/// display columns per `char`, not bytes (a wide CJK char takes two columns).
fn truncate_to_width(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if display_width(text) <= width {
        return text.to_string();
    }
    if width == 1 {
        // A single column: keep the first char only when it is narrow; a wide
        // char cannot fit, so the ellipsis marks the truncation instead.
        return match text.chars().next() {
            Some(c) if UnicodeWidthChar::width(c) == Some(1) => c.to_string(),
            _ => "…".to_string(),
        };
    }
    let budget = width - 1;
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > budget {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn three() -> Windows {
        let mut w = Windows::new();
        w.push("a", "sh");
        w.push("b", "sh");
        w.push("c", "sh");
        w
    }

    #[test]
    fn push_activates_the_new_window() {
        let mut w = Windows::new();
        assert_eq!(w.active_index(), None);
        assert_eq!(w.push("", "sh"), 0);
        assert_eq!(w.active_index(), Some(0));
        assert_eq!(w.push("", "sh"), 1);
        assert_eq!(w.active_index(), Some(1));
    }

    #[test]
    fn close_active_first_focuses_next() {
        let mut w = three();
        w.jump(1);
        assert_eq!(w.close(0), Some(0));
        assert_eq!(w.len(), 2);
        assert_eq!(w.active_index(), Some(0));
        assert_eq!(w.active().unwrap().title(), "b");
    }

    #[test]
    fn close_active_middle_focuses_right_neighbour() {
        let mut w = three();
        w.jump(2);
        assert_eq!(w.close(1), Some(1));
        assert_eq!(w.active().unwrap().title(), "c");
    }

    #[test]
    fn close_active_last_focuses_left_neighbour() {
        let mut w = three();
        w.jump(3);
        assert_eq!(w.close(2), Some(1));
        assert_eq!(w.active().unwrap().title(), "b");
    }

    #[test]
    fn close_only_window_empties_model() {
        let mut w = Windows::new();
        w.push("a", "sh");
        assert_eq!(w.close(0), None);
        assert!(w.is_empty());
        assert_eq!(w.active_index(), None);
        assert_eq!(w.next(), None);
        assert_eq!(w.previous(), None);
    }

    #[test]
    fn close_left_of_active_keeps_same_window_active() {
        let mut w = three();
        w.jump(3);
        assert_eq!(w.close(0), Some(1));
        assert_eq!(w.active().unwrap().title(), "c");
    }

    #[test]
    fn close_out_of_range_is_a_no_op() {
        let mut w = three();
        w.jump(2);
        assert_eq!(w.close(9), Some(1));
        assert_eq!(w.len(), 3);
    }

    #[test]
    fn next_wraps_around() {
        let mut w = three();
        w.jump(3);
        assert_eq!(w.next(), Some(0));
        assert_eq!(w.next(), Some(1));
    }

    #[test]
    fn previous_wraps_around() {
        let mut w = three();
        w.jump(1);
        assert_eq!(w.previous(), Some(2));
        assert_eq!(w.previous(), Some(1));
    }

    #[test]
    fn jump_is_one_based_and_ignores_out_of_range() {
        let mut w = three();
        assert_eq!(w.jump(2), Some(1));
        assert_eq!(w.jump(0), Some(1));
        assert_eq!(w.jump(4), Some(1));
        assert_eq!(w.jump(3), Some(2));
    }

    #[test]
    fn title_falls_back_from_osc_to_program_to_index() {
        let mut w = Windows::new();
        let a = w.push("", "");
        let b = w.push("", "bash");
        let c = w.push("vim", "bash");
        assert_eq!(w.resolved_title(a).as_deref(), Some("1"));
        assert_eq!(w.resolved_title(b).as_deref(), Some("bash"));
        assert_eq!(w.resolved_title(c).as_deref(), Some("vim"));
        assert_eq!(w.resolved_title(9), None);
        w.set_title(a, "htop");
        assert_eq!(w.resolved_title(a).as_deref(), Some("htop"));
        w.set_title(a, "");
        assert_eq!(w.resolved_title(a).as_deref(), Some("1"));
    }

    #[test]
    fn long_non_ascii_title_is_truncated_by_character() {
        // Each CJK char is two columns: with 5 columns the cut lands after
        // "日本" (4 columns) plus the one-column ellipsis.
        let truncated = truncate_to_width("日本語のタイトル", 5);
        assert_eq!(truncated, "日本…");
        assert!(display_width(&truncated) <= 5);
        // Never splits a char and never cuts inside its UTF-8 bytes.
        for width in 0..=10 {
            let out = truncate_to_width("日本語のタイトル", width);
            assert!(display_width(&out) <= width.max(1));
            assert!(out.is_char_boundary(out.len()));
        }
    }

    #[test]
    fn truncate_single_column_never_emits_a_wide_char() {
        assert_eq!(truncate_to_width("日本", 1), "…");
        assert_eq!(truncate_to_width("ab", 1), "a");
        assert_eq!(truncate_to_width("ab", 0), "");
    }

    #[test]
    fn bar_row_marks_only_the_active_tab() {
        let mut w = three();
        w.jump(2);
        let row = w.bar_row(30);
        assert_eq!(row.segments.len(), 3);
        assert_eq!(row.width(), 30);
        assert_eq!(
            row.segments.iter().map(|s| s.active).collect::<Vec<_>>(),
            vec![false, true, false]
        );
        assert!(row.segments.iter().all(|s| s.width == 10));
    }

    #[test]
    fn bar_row_is_empty_without_windows_or_width() {
        let w = Windows::new();
        assert_eq!(w.bar_row(80), BarRow::default());
        let mut w = three();
        w.jump(1);
        assert_eq!(w.bar_row(0), BarRow::default());
    }

    #[test]
    fn bar_row_scrolls_to_keep_active_visible_when_narrow() {
        let mut w = Windows::new();
        for _ in 0..5 {
            w.push("", "");
        }
        w.jump(5);
        let row = w.bar_row(3);
        assert_eq!(row.segments.len(), 3);
        assert_eq!(row.width(), 3);
        // Tabs 3,4,5 are visible; the active (5th) is the last segment.
        assert_eq!(row.segments[2].text, "5");
        assert!(row.segments[2].active);
        assert!(!row.segments[0].active);
    }

    #[test]
    fn row_mapping_edges_both_directions() {
        let rows = 24;
        assert_eq!(window_row(0, rows), None, "row 0 is the bar");
        assert_eq!(window_row(1, rows), Some(0));
        assert_eq!(window_row(23, rows), Some(22));
        assert_eq!(window_row(24, rows), None);
        assert_eq!(screen_row(0, rows), Some(1));
        assert_eq!(screen_row(22, rows), Some(23));
        assert_eq!(screen_row(23, rows), None);
        for r in 0..rows - 1 {
            assert_eq!(screen_row(window_row(r + 1, rows).unwrap(), rows), Some(r + 1));
        }
        assert_eq!(window_row(1, 1), None, "a bar-only terminal has no window rows");
        assert_eq!(screen_row(0, 1), None);
    }
}
