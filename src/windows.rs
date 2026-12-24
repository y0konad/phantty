//! Browser-style window (tab) model for phantty.
//!
//! Pure decision layer: no I/O, no Wayland, no pty, no terminal state. T2 wires it
//! to the terminals and the renderer, T3 to the input encoder. Everything that can
//! be decided without a compositor (S6) lives here and is unit-tested.
//!
//! T2 wires it to the terminals, the renderer and the input encoder.

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// A coding agent that gets its own name and color in the bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Agent {
    Claude,
    Pi,
    Agy,
}

/// One window (tab): the title its child published (OSC 0/2, may be empty) and the
/// program name it was started with (may be empty).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowEntry {
    title: String,
    program: String,
    agent: Option<Agent>,
    /// Folder of the foreground process, empty until probed.
    folder: String,
    /// Color slot of a window that runs no agent.
    slot: usize,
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
    /// Bumped by every mutation that can change the bar; the bar cache keys on it.
    revision: u64,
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

    /// Counter bumped by every change the bar could show, so a cached bar row
    /// only has to be rebuilt when this or the width changed.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    fn touch(&mut self) {
        self.revision = self.revision.wrapping_add(1);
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
    pub fn get(&self, index: usize) -> Option<&WindowEntry> {
        self.entries.get(index)
    }

    /// Append a window and focus it (browser behaviour: a new tab becomes the
    /// visible one). Returns its index.
    pub fn push(&mut self, title: impl Into<String>, program: impl Into<String>) -> usize {
        // The least used color, so neighbours differ and closed colors come back.
        let slot = (0..SHELL_TINTS)
            .min_by_key(|&slot| self.entries.iter().filter(|e| e.slot == slot).count())
            .unwrap_or(0);
        self.entries.push(WindowEntry {
            title: title.into(),
            program: program.into(),
            agent: None,
            folder: String::new(),
            slot,
        });
        self.active = self.entries.len() - 1;
        self.touch();
        self.active
    }

    /// Update the OSC title of the window at `index` (no-op when out of range).
    pub fn set_title(&mut self, index: usize, title: impl Into<String>) {
        let title = title.into();
        let Some(entry) = self.entries.get_mut(index) else {
            return;
        };
        if entry.title == title {
            return;
        }
        entry.title = title;
        self.touch();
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
        self.touch();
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
        self.touch();
        Some(self.active)
    }

    /// Focus the previous window, wrapping around. Returns the new active index.
    pub fn previous(&mut self) -> Option<usize> {
        if self.entries.is_empty() {
            return None;
        }
        self.active = (self.active + self.entries.len() - 1) % self.entries.len();
        self.touch();
        Some(self.active)
    }

    /// Focus the `number`-th window, 1-based (`Ctrl+Shift+1..9`). Out of range is
    /// a no-op. Returns the active index afterwards.
    pub fn jump(&mut self, number: usize) -> Option<usize> {
        if number >= 1 && number <= self.entries.len() {
            self.active = number - 1;
            self.touch();
        }
        self.active_index()
    }

    /// Record what runs in the window at `index` (no-op when out of range).
    pub fn set_identity(&mut self, index: usize, agent: Option<Agent>, folder: &str) {
        let Some(entry) = self.entries.get_mut(index) else {
            return;
        };
        if entry.agent == agent && entry.folder == folder {
            return;
        }
        entry.agent = agent;
        entry.folder = folder.to_string();
        self.touch();
    }

    /// Resolve the name a window shows: the agent it runs, else its folder, else
    /// (when neither could be probed) the OSC title, the program name, or the
    /// 1-based index.
    pub fn resolved_title(&self, index: usize) -> Option<String> {
        let entry = self.entries.get(index)?;
        let name = match entry.agent {
            Some(Agent::Claude) => "claude",
            Some(Agent::Pi) => "pi",
            Some(Agent::Agy) => "agy",
            None => [entry.folder.as_str(), entry.title(), entry.program()]
                .into_iter()
                .find(|name| !name.is_empty())
                .unwrap_or_default(),
        };
        if name.is_empty() {
            Some((index + 1).to_string())
        } else {
            Some(name.to_string())
        }
    }

    /// Lay the bar out for a terminal `cols` columns wide (row 0).
    ///
    /// Each tab is ` N title ` (title capped at [`MAX_TITLE_COLS`] columns), so it
    /// owns `len(N) + title + 3` columns. A right-aligned ` N/T ` counter closes
    /// the row when there is more than one window. When the tabs do not fit, every
    /// inactive tab collapses to its number (` N `) and the active tab keeps its
    /// title; if that still overflows, tabs far from the active one are dropped
    /// (scrolling), and as a last resort the active tab itself is clipped.
    pub fn bar_row(&self, cols: usize) -> BarRow {
        let n = self.entries.len();
        if n == 0 || cols == 0 {
            return BarRow::default();
        }
        let counter = if n > 1 {
            format!(" {}/{} ", self.active + 1, n)
        } else {
            String::new()
        };
        let counter_w = display_width(&counter);
        // A counter that leaves no room for the active tab is not worth showing.
        let (counter, budget) = if counter_w + 4 <= cols {
            (counter, cols - counter_w)
        } else {
            (String::new(), cols)
        };

        let numbers: Vec<String> = (1..=n).map(|i| i.to_string()).collect();
        let titles: Vec<String> = (0..n)
            .map(|i| {
                let t = self.resolved_title(i).unwrap_or_default();
                truncate_to_width(&t, MAX_TITLE_COLS)
            })
            .collect();
        let full: Vec<usize> = (0..n)
            .map(|i| 3 + numbers[i].len() + display_width(&titles[i]))
            .collect();
        let collapsed = |i: usize| numbers[i].len() + 2;

        let fits = full.iter().sum::<usize>() <= budget;
        let mut widths: Vec<usize> = (0..n)
            .map(|i| if fits || i == self.active { full[i] } else { collapsed(i) })
            .collect();

        // Scroll: drop far tabs (left first, then right) until the rest fits.
        let (mut start, mut end) = (0, n);
        while widths[start..end].iter().sum::<usize>() > budget && start < self.active {
            start += 1;
        }
        while widths[start..end].iter().sum::<usize>() > budget && end - 1 > self.active {
            end -= 1;
        }
        // Last resort: clip the active tab to what is left.
        let others: usize = (start..end).filter(|&i| i != self.active).map(|i| widths[i]).sum();
        widths[self.active] = widths[self.active].min(budget.saturating_sub(others).max(1));

        let mut segments = Vec::with_capacity(end - start + 2);
        let mut used = 0;
        for i in start..end {
            let active = i == self.active;
            let text = if active || fits {
                format!(" {} {} ", numbers[i], titles[i])
            } else {
                format!(" {} ", numbers[i])
            };
            used += widths[i];
            segments.push(BarSegment {
                text: truncate_to_width(&text, widths[i]),
                width: widths[i],
                active,
                role: SegmentRole::Tab,
                num_len: numbers[i].len(),
                tint: match self.entries[i].agent {
                    Some(Agent::Claude) => Tint::Claude,
                    Some(Agent::Pi) => Tint::Pi,
                    Some(Agent::Agy) => Tint::Agy,
                    None => Tint::Shell(self.entries[i].slot),
                },
            });
        }
        let filler = cols.saturating_sub(used + display_width(&counter));
        if filler > 0 {
            segments.push(BarSegment::plain(SegmentRole::Filler, String::new(), filler));
        }
        if !counter.is_empty() {
            let w = display_width(&counter);
            segments.push(BarSegment::plain(SegmentRole::Counter, counter, w));
        }
        BarRow { segments }
    }
}

/// Colors the windows that run no agent rotate through.
pub const SHELL_TINTS: usize = 4;

/// Longest title (in columns) a tab shows before it is cut with `…`.
const MAX_TITLE_COLS: usize = 24;

/// Caches the bar row for the last `(revision, cols)` key.
///
/// The per-frame path asks for the row at the same width with no model change
/// almost every frame, so the layout (and its allocations) only runs on a real
/// change. `Windows::bar_row` stays the single builder.
#[derive(Debug, Default)]
pub struct BarCache {
    key: Option<(u64, usize)>,
    row: BarRow,
}

impl BarCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// The bar row for `windows` at `cols`, plus whether this call rebuilt it so
    /// the renderer repaints the bar band only when its content changed.
    pub fn row(&mut self, windows: &Windows, cols: usize) -> (&BarRow, bool) {
        let key = (windows.revision(), cols);
        let rebuilt = self.key != Some(key);
        if rebuilt {
            self.row = windows.bar_row(cols);
            self.key = Some(key);
        }
        (&self.row, rebuilt)
    }
}

/// The color that identifies a tab: fixed per agent, else a per-window slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tint {
    Claude,
    Pi,
    Agy,
    Shell(usize),
}

/// What a bar segment is: a window tab, the empty stretch, or the `N/T` counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentRole {
    Tab,
    Filler,
    Counter,
}

/// One tab's contribution to the bar row: the text to blit, the columns the tab
/// owns (highlight covers all of them), and whether it is the active tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BarSegment {
    pub text: String,
    pub width: usize,
    pub active: bool,
    pub role: SegmentRole,
    /// Digits of the window number (they start at column 1 of a tab).
    pub num_len: usize,
    pub tint: Tint,
}

impl BarSegment {
    fn plain(role: SegmentRole, text: String, width: usize) -> Self {
        Self { text, width, active: false, role, num_len: 0, tint: Tint::Shell(0) }
    }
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

    fn line(row: &BarRow) -> String {
        row.segments
            .iter()
            .map(|s| format!("{:<w$}", s.text, w = s.width))
            .collect()
    }

    fn named(titles: &[&str]) -> Windows {
        let mut w = Windows::new();
        for t in titles {
            w.push(*t, "");
        }
        w
    }

    #[test]
    fn bar_row_matches_design_at_60_cols() {
        let mut w = named(&["y0konad@y0koarch", "htb", "nvim ribon"]);
        w.jump(1);
        let row = w.bar_row(60);
        assert_eq!(
            line(&row),
            " 1 y0konad@y0koarch  2 htb  3 nvim ribon                1/3 "
        );
        assert_eq!(row.width(), 60);
        let tabs: Vec<_> = row.segments.iter().filter(|s| s.role == SegmentRole::Tab).collect();
        assert_eq!(tabs.iter().map(|s| s.active).collect::<Vec<_>>(), vec![true, false, false]);
        assert!(tabs.iter().all(|s| s.num_len == 1));
    }

    #[test]
    fn single_window_hides_the_counter() {
        let w = named(&["y0konad@y0koarch"]);
        let row = w.bar_row(60);
        assert_eq!(line(&row), format!("{:<60}", " 1 y0konad@y0koarch "));
        assert!(row.segments.iter().all(|s| s.role != SegmentRole::Counter));
    }

    #[test]
    fn long_title_is_cut_at_24_columns() {
        let w = named(&["cargo test --release --workspace -- --nocapture", "htb", "nvim ribon"]);
        let mut w = w;
        w.jump(1);
        assert_eq!(
            line(&w.bar_row(60)),
            " 1 cargo test --release --…  2 htb  3 nvim ribon        1/3 "
        );
    }

    #[test]
    fn ten_windows_collapse_inactive_tabs_to_numbers() {
        let mut w = named(&["a", "b", "nvim ribon", "d", "e", "f", "g", "h", "i", "j"]);
        w.jump(3);
        let row = w.bar_row(60);
        assert_eq!(
            line(&row),
            " 1  2  3 nvim ribon  4  5  6  7  8  9  10              3/10 "
        );
        assert_eq!(row.width(), 60);
        let ten = row.segments.iter().find(|s| s.text == " 10 ").unwrap();
        assert_eq!(ten.num_len, 2);
    }

    #[test]
    fn japanese_title_counts_two_columns_per_char() {
        let mut w = named(&["y0konad@y0koarch", "htb", "日本語ノート"]);
        w.jump(3);
        let row = w.bar_row(60);
        assert_eq!(row.width(), 60);
        assert!(line(&row).contains(" 3 日本語ノート "));
    }

    #[test]
    fn untitled_window_shows_its_program() {
        let mut w = Windows::new();
        w.push("", "zsh");
        w.push("x", "");
        assert!(line(&w.bar_row(40)).starts_with(" 1 zsh  2 x "));
    }

    #[test]
    fn narrow_bar_keeps_the_active_tab_visible() {
        let mut w = named(&["a", "b", "c", "d", "e"]);
        w.jump(5);
        for cols in 1..12 {
            let row = w.bar_row(cols);
            assert!(row.width() <= cols, "cols={cols}");
            assert!(row.segments.iter().any(|s| s.active), "cols={cols}");
        }
    }

    #[test]
    fn bar_row_is_empty_without_windows_or_width() {
        let w = Windows::new();
        assert_eq!(w.bar_row(80), BarRow::default());
        let mut w = three();
        w.jump(1);
        assert_eq!(w.bar_row(0), BarRow::default());
    }

    fn assert_bumps(w: &mut Windows, change: impl FnOnce(&mut Windows)) {
        let before = w.revision();
        change(w);
        assert!(w.revision() > before, "revision did not bump");
    }

    #[test]
    fn revision_bumps_on_every_bar_visible_change() {
        let mut w = Windows::new();
        for title in ["a", "b", "c"] {
            assert_bumps(&mut w, |w| {
                w.push(title, "sh");
            });
        }
        assert_bumps(&mut w, |w| {
            w.next();
        });
        assert_bumps(&mut w, |w| {
            w.previous();
        });
        assert_bumps(&mut w, |w| {
            w.jump(1);
        });
        assert_bumps(&mut w, |w| {
            w.set_title(0, "renamed");
        });
        assert_bumps(&mut w, |w| {
            w.close(2);
        });
    }

    #[test]
    fn set_title_with_the_same_text_does_not_bump_the_revision() {
        let mut w = named(&["a", "b"]);
        let before = w.revision();
        w.set_title(0, "a");
        assert_eq!(w.revision(), before, "an identical title is a no-op");
    }

    #[test]
    fn bar_cache_rebuilds_only_when_the_key_changes() {
        let mut w = named(&["a", "b"]);
        let mut cache = BarCache::new();
        let at_40 = cache.row(&w, 40).0.clone();
        assert_eq!(cache.row(&w, 40).0, &at_40, "same key reuses the row");
        assert!(!cache.row(&w, 40).1, "and reports no rebuild");
        assert_eq!(cache.row(&w, 40).0.width(), 40);

        // Changing the model without bumping the revision must not rebuild:
        // the cache is keyed on (revision, cols), not on the entries themselves.
        w.entries[0].title = "sneaky".to_string();
        assert_eq!(cache.row(&w, 40).0, &at_40, "no revision bump, no rebuild");
        w.set_title(0, "renamed");
        let (row, rebuilt) = cache.row(&w, 40);
        assert_ne!(row, &at_40, "a revision bump rebuilds");
        assert!(rebuilt, "and says so");

        let rebuilt = cache.row(&w, 40).0.clone();
        assert_eq!(cache.row(&w, 60).0.width(), 60, "a cols change rebuilds");
        assert_eq!(cache.row(&w, 40).0, &rebuilt, "returning to the old key rebuilds it again");
    }

    #[test]
    fn bar_cache_lets_a_title_change_reach_the_bar() {
        let mut w = named(&["a", "b"]);
        let mut cache = BarCache::new();
        assert!(line(cache.row(&w, 40).0).contains(" 1 a "));
        w.set_title(0, "zzz");
        assert!(line(cache.row(&w, 40).0).contains(" 1 zzz "));
    }

    #[test]
    fn bar_row_and_cache_cost_per_call() {
        let mut w = named(&["y0konad@y0koarch", "htb", "nvim ribon"]);
        w.jump(2);
        const N: u32 = 10_000;

        let start = std::time::Instant::now();
        for _ in 0..N {
            std::hint::black_box(w.bar_row(120));
        }
        let direct_us = start.elapsed().as_secs_f64() * 1e6 / f64::from(N);

        let mut cache = BarCache::new();
        std::hint::black_box(cache.row(&w, 120));
        let start = std::time::Instant::now();
        for _ in 0..N {
            std::hint::black_box(cache.row(&w, 120));
        }
        let cached_us = start.elapsed().as_secs_f64() * 1e6 / f64::from(N);

        println!("bar_cost: bar_row {direct_us:.3} us/call, cached {cached_us:.3} us/call");
    }

    #[test]
    fn identity_replaces_the_published_title_with_folder_or_agent() {
        let mut w = named(&["y0konad@y0koarch:~", "✳ Diseño de la barra"]);
        w.set_identity(0, None, "phantty");
        w.set_identity(1, Some(Agent::Claude), "phantty");
        assert!(line(&w.bar_row(60)).starts_with(" 1 phantty  2 claude "));
    }

    #[test]
    fn identity_only_bumps_the_revision_when_it_changes() {
        let mut w = named(&["a"]);
        w.set_identity(0, None, "dev");
        let before = w.revision();
        w.set_identity(0, None, "dev");
        assert_eq!(w.revision(), before);
        w.set_identity(0, Some(Agent::Agy), "dev");
        assert_ne!(w.revision(), before);
    }

    #[test]
    fn agents_have_fixed_tints_and_shells_get_distinct_ones() {
        let mut w = named(&["a", "b", "c", "d"]);
        w.set_identity(1, Some(Agent::Claude), "x");
        w.set_identity(2, Some(Agent::Pi), "x");
        let tints = |w: &Windows| -> Vec<Tint> {
            w.bar_row(80)
                .segments
                .iter()
                .filter(|s| s.role == SegmentRole::Tab)
                .map(|s| s.tint)
                .collect()
        };
        assert_eq!(
            tints(&w),
            vec![Tint::Shell(0), Tint::Claude, Tint::Pi, Tint::Shell(3)]
        );
        // A closed window frees its color for the next one.
        w.close(0);
        w.push("e", "");
        assert_eq!(tints(&w).last(), Some(&Tint::Shell(0)));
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

#[cfg(test)]
mod property_tests {
    use super::*;

    /// The bar must never claim more columns than the terminal has, must always
    /// keep the active tab on it, and must never emit a zero-width segment or a
    /// piece of text wider than its slot. Swept over every combination the guard
    /// in `bar_row` has to survive.
    #[test]
    fn bar_row_never_exceeds_cols_and_keeps_the_active_tab() {
        for n in 1..=20usize {
            for cols in 1..=160usize {
                for active in 0..n {
                    let mut w = Windows::new();
                    for i in 0..n {
                        let title = match i % 4 {
                            0 => String::new(),
                            1 => "x".repeat(i * 3),
                            2 => "日本語ノート".repeat(1 + i % 5),
                            _ => format!("tab-{i}"),
                        };
                        w.push(title, if i % 3 == 0 { "sh" } else { "" });
                    }
                    w.jump(active + 1);
                    let row = w.bar_row(cols);
                    assert!(row.width() <= cols, "n={n} cols={cols} active={active}");
                    assert!(row.segments.iter().any(|s| s.active));
                    for s in &row.segments {
                        assert!(s.width > 0);
                        assert!(display_width(&s.text) <= s.width);
                    }
                }
            }
        }
    }
}
