//! Core terminal state machine, grid, scrollback ring buffer, and selection.

pub mod cell;
pub mod kitty;
pub mod parser;

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cell::{Cell, CellFlags, Color, Rgb};

/// Safety ceiling for DEC Mode 2026 synchronized output so a buggy or killed app
/// that forgets to send `CSI ? 2026 l` can never freeze the display.
pub const SYNC_OUTPUT_TIMEOUT: Duration = Duration::from_millis(100);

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

/// Integer pixel geometry of the viewport, published by the window layer because only it
/// knows the real cell metrics. `0` means "unknown": the size-report queries stay
/// unanswered rather than handing a program a bogus `0x0` cell size it would then use to
/// scale images.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PixelMetrics {
    /// Width of one terminal cell in physical pixels.
    pub cell_width: usize,
    /// Height of one terminal cell in physical pixels.
    pub cell_height: usize,
    /// Width of the text area (the grid extent the renderer draws into) in pixels.
    pub viewport_width: usize,
    /// Height of the text area (the grid extent the renderer draws into) in pixels.
    pub viewport_height: usize,
}

impl PixelMetrics {
    /// The cell size is answerable only when both cell dimensions are known.
    fn cell_known(self) -> bool {
        self.cell_width > 0 && self.cell_height > 0
    }

    /// The text area is answerable only when both viewport dimensions are known.
    fn viewport_known(self) -> bool {
        self.viewport_width > 0 && self.viewport_height > 0
    }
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
        .is_some_and(|cell| cell.flags().contains(CellFlags::WRAPLINE))
}

/// Mark (or unmark) a row as continuing into the next one (soft wrap).
fn set_row_wrapped(cells: &mut [Cell], wrapped: bool) {
    let Some(last) = cells.last_mut() else {
        return;
    };
    if wrapped {
        last.insert_flag(CellFlags::WRAPLINE);
    } else {
        last.remove_flag(CellFlags::WRAPLINE);
    }
}

/// Whether this row carries the fixed-width `NO_REFLOW` marker (prompt/HUD row).
fn row_no_reflow(cells: &[Cell]) -> bool {
    cells.first().is_some_and(Cell::no_reflow)
}

/// Mark (or unmark) a non-empty row as fixed-width (`NO_REFLOW`) so widening and
/// later narrowing never splits a prompt header or HUD bar onto multiple rows.
fn set_row_no_reflow(cells: &mut [Cell], value: bool) {
    if let Some(first) = cells.first_mut() {
        if !value || !first.is_default_blank() {
            first.set_no_reflow(value);
        }
    }
}

/// True if a single hard-newline line looks like a horizontal prompt/HUD box row
/// (e.g. Starship `┌─ > USER ─────── date ─┐`) with a fill run of >= 4 rule glyphs.
fn is_box_rule_row(cells: &[Cell]) -> bool {
    let is_box_edge = |c: char| {
        matches!(
            c,
            '┌' | '╭' | '├' | '└' | '╰' | '┐' | '╮' | '┤' | '┘' | '╯' | '─' | '━' | '═'
        )
    };
    let is_rule = |c: char| matches!(c, '─' | '━' | '═' | '┄' | '┈' | '╌' | '╍');
    let first_edge = cells.first().is_some_and(|cell| is_box_edge(cell.c()));
    let last_edge = cells.last().is_some_and(|cell| is_box_edge(cell.c()));
    if !first_edge && !last_edge {
        return false;
    }
    let mut run = 0usize;
    for cell in cells {
        if is_rule(cell.c()) {
            run += 1;
            if run >= 4 {
                return true;
            }
        } else {
            run = 0;
        }
    }
    false
}

/// Drop the trailing blank cells of a logical line: they carry no content and would
/// otherwise inflate the row count when the line is re-split at a narrower width.
fn trim_line_tail(cells: &mut Vec<Cell>) {
    while cells.last().is_some_and(Cell::is_default_blank) {
        cells.pop();
    }
}

/// A row may not end with a `WIDE_CHAR` whose spacer was truncated, and a
/// trailing `WIDE_SPACER` must keep its lead immediately to its left (S3).
fn repair_wide_boundary(cells: &mut [Cell]) {
    let Some(last) = cells.len().checked_sub(1) else {
        return;
    };
    if cells[last].flags().contains(CellFlags::WIDE_CHAR) {
        cells[last] = Cell::default();
    } else if cells[last].flags().contains(CellFlags::WIDE_SPACER) {
        let has_lead = last > 0 && cells[last - 1].flags().contains(CellFlags::WIDE_CHAR);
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

/// Largest inline-image payload accepted from the PTY, in decoded bytes. Anything bigger is
/// dropped so a hostile or broken program cannot grow the terminal's heap without bound.
pub const MAX_INLINE_IMAGE_BYTES: usize = 16 * 1024 * 1024;

/// Requested size of an inline image along one axis (S4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellSpan {
    /// Derive the span from the reported cell size (S2), preserving the aspect ratio.
    Auto,
    /// An explicit span in terminal cells.
    Cells(usize),
}

/// One parsed iTerm2 inline image. This is the parser's record: the terminal decodes and
/// stores it as soon as the sequence completes (`Terminal::store_image`), so it never lives
/// beyond that step and keeps only what the sequence declared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineImage {
    /// Decoded file bytes, exactly as they arrived (PNG for pi-tui).
    pub bytes: Vec<u8>,
    /// Mime type sniffed from the magic bytes, `None` when unrecognised.
    pub mime: Option<&'static str>,
    /// `inline=1` was present: the image is meant to be drawn, not saved to disk.
    pub inline: bool,
    /// Decoded `name=<base64>` argument, when the sequence carried one.
    pub name: Option<String>,
    /// Requested width in cells.
    pub width: CellSpan,
    /// Requested height in cells.
    pub height: CellSpan,
    /// `preserveAspectRatio`: true unless the sequence says `0`, as in iTerm2.
    pub preserve_aspect_ratio: bool,
    /// Cursor row (a grid row; stored as the absolute line `scrollback.len() + row`).
    pub row: usize,
    /// Cursor column where the image starts.
    pub col: usize,
}

/// Memory ceiling for the decoded images the terminal keeps for drawing. The oldest image is
/// evicted first when a new one would cross it.
pub const MAX_IMAGE_MEMORY_BYTES: usize = 64 * 1024 * 1024;

/// Pixel box an inline image occupies inside its cell span (S4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImagePlacement {
    /// Reserved width in terminal cells.
    pub cols: usize,
    /// Reserved height in terminal rows.
    pub rows: usize,
    /// Pixel box the image is scaled into, never wider than `cols` cells and never taller
    /// than `rows` rows, so it cannot spill into the cells reserved for following text.
    pub target_width: usize,
    pub target_height: usize,
    /// Offset of the pixel box inside the cell box, non-zero only when an explicit box is
    /// letterboxed to keep the aspect ratio.
    pub offset_x: usize,
    pub offset_y: usize,
}

/// Decoded RGBA8 pixels of an inline image plus the box they are drawn into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedImage {
    /// Source width in pixels.
    pub width: usize,
    /// Source height in pixels.
    pub height: usize,
    /// RGBA8, exactly `width * height * 4` bytes, row-major.
    pub rgba: Arc<Vec<u8>>,
    /// The cell span and pixel box this image is scaled into.
    pub placement: ImagePlacement,
    /// Optional source-rectangle crop `(x, y, w, h)` in pixels (used by Kitty scrolling).
    pub source_rect: Option<(usize, usize, usize, usize)>,
}

impl DecodedImage {
    /// Source rectangle clamped to valid image bounds `(x, y, w, h)`.
    pub fn source_rect_clamped(&self) -> (usize, usize, usize, usize) {
        match self.source_rect {
            Some((x, y, w, h)) => {
                let sx = x.min(self.width.saturating_sub(1));
                let sy = y.min(self.height.saturating_sub(1));
                let sw = w.min(self.width.saturating_sub(sx));
                let sh = h.min(self.height.saturating_sub(sy));
                (sx, sy, sw, sh)
            }
            None => (0, 0, self.width, self.height),
        }
    }
}

/// An inline image the terminal owns: decoded, placed and anchored to the absolute grid line
/// it was emitted at, so scrolling keeps it attached to its content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredImage {
    /// Absolute line (`scrollback.len() + grid row`, the `GridPoint` numbering) of the anchor.
    pub line: usize,
    /// Column the image starts at.
    pub col: usize,
    /// `name=` from the sequence, when it carried one.
    pub name: Option<String>,
    /// `inline=1`: the image is meant to be drawn. iTerm2 downloads `inline=0` instead.
    pub inline: bool,
    /// Decoded pixels and where they go.
    pub pixels: DecodedImage,
    /// The screen the image was emitted on. An image only draws on its own screen, so leaving
    /// the alternate screen cannot paint alt-screen images over the shell's rows.
    pub alt_screen: bool,
    /// Kitty image ID when created by the Kitty graphics protocol (`None` for iTerm2).
    pub kitty_id: Option<u32>,
}

impl StoredImage {
    /// Bytes this image costs the store: the pixel buffer, the decoded name and the image's own
    /// bookkeeping. Kitty placements share their pixel buffer with `KittyStore` via `Arc`, so
    /// only their placement bookkeeping is counted here.
    fn memory_bytes(&self) -> usize {
        if self.kitty_id.is_some() {
            return std::mem::size_of::<Self>();
        }
        self.pixels.rgba.len()
            + self.name.as_ref().map_or(0, |name| name.len())
            + std::mem::size_of::<Self>()
    }

    /// Whether this image belongs on the screen that is currently showing.
    pub fn draws_on_current_screen(&self, in_alt_screen: bool) -> bool {
        self.inline && self.alt_screen == in_alt_screen
    }

    /// Cell rows the image reserves below its anchor line.
    pub fn rows(&self) -> usize {
        self.pixels.placement.rows
    }

}

/// Cut raw PTY bytes into segments that each end at an OSC terminator: `BEL` (`0x07`) or
/// `ST` (`ESC \\`). An OSC payload cannot contain a BEL and every `ST` ends some sequence, so
/// each inline-image OSC completes exactly one segment.
fn osc_terminated_segments(bytes: &[u8]) -> OscSegments<'_> {
    OscSegments {
        bytes,
        start: 0,
        pos: 0,
    }
}

struct OscSegments<'a> {
    bytes: &'a [u8],
    start: usize,
    pos: usize,
}

impl<'a> Iterator for OscSegments<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        if self.start >= self.bytes.len() {
            return None;
        }
        let mut end = self.bytes.len();
        let mut i = self.pos;
        while i < self.bytes.len() {
            let Some(rel) = self.bytes[i..].iter().position(|&b| b == 0x07 || b == 0x1b) else {
                break;
            };
            i += rel;
            if self.bytes[i] == 0x07 {
                end = i + 1;
                break;
            }
            if self.bytes.get(i + 1) == Some(&b'\\') {
                end = i + 2;
                break;
            }
            i += 1;
        }
        self.pos = end;
        let segment = &self.bytes[self.start..end];
        self.start = end;
        Some(segment)
    }
}

/// Decode a PNG payload into RGBA8. Every failure (not a PNG, truncated, corrupt, larger than
/// the image memory ceiling) returns `None` so the caller drops the image silently instead of
/// drawing part of it.
///
/// Only PNG is decoded today: that is what pi-tui sends (`pi-tui/dist/terminal-image.js:283`)
/// and the only format the iTerm2 path is proven with.
pub fn decode_png(bytes: &[u8]) -> Option<(usize, usize, Vec<u8>)> {
    decode_png_with_budget(bytes, MAX_IMAGE_PIXELS)
}

/// Whether a `width`x`height` canvas is inside the pixel budget. Checked against the PNG header
/// before any pixel work, so a hostile file cannot stall the reader thread under the terminal
/// mutex by claiming a huge canvas.
fn pixel_budget_allows(width: u32, height: u32, max_pixels: usize) -> bool {
    let pixels = (width as u64).saturating_mul(height as u64);
    pixels > 0 && pixels <= max_pixels as u64
}

/// `decode_png` with an explicit pixel budget, so the budget check can be tested without
/// encoding a multi-megapixel image.
fn decode_png_with_budget(bytes: &[u8], max_pixels: usize) -> Option<(usize, usize, Vec<u8>)> {
    let mut decoder = png::Decoder::new_with_limits(
        std::io::Cursor::new(bytes),
        png::Limits {
            bytes: MAX_IMAGE_MEMORY_BYTES,
        },
    );
    // 8-bit samples with an alpha channel, so every accepted PNG lands in one uniform shape.
    decoder.set_transformations(
        png::Transformations::normalize_to_color8() | png::Transformations::ALPHA,
    );
    let mut reader = decoder.read_info().ok()?;
    // The header gives the canvas size before a single pixel is decoded.
    let info = reader.info();
    if !pixel_budget_allows(info.width, info.height, max_pixels) {
        return None;
    }
    let buffer_size = reader.output_buffer_size()?;
    if buffer_size > MAX_IMAGE_MEMORY_BYTES {
        return None;
    }
    let mut buf = vec![0u8; buffer_size];
    let frame = reader.next_frame(&mut buf).ok()?;
    buf.truncate(frame.buffer_size());
    let width = frame.width as usize;
    let height = frame.height as usize;
    let rgba = to_rgba8(&buf, frame.color_type, frame.line_size, width, height)?;
    Some((width, height, rgba))
}

/// Normalise one decoded PNG frame to RGBA8, dropping the row padding the decoder may add.
fn to_rgba8(
    buf: &[u8],
    color_type: png::ColorType,
    line_size: usize,
    width: usize,
    height: usize,
) -> Option<Vec<u8>> {
    let channels = match color_type {
        png::ColorType::Grayscale => 1,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        // `EXPAND` turns indexed images into RGB(A) before we ever see them.
        png::ColorType::Indexed => return None,
    };
    if width == 0 || height == 0 {
        return None;
    }
    let row_bytes = width.checked_mul(channels)?;
    if line_size < row_bytes || buf.len() < line_size.checked_mul(height)? {
        return None;
    }
    let mut rgba = Vec::with_capacity(width.checked_mul(height)?.checked_mul(4)?);
    for row in 0..height {
        let start = row * line_size;
        for pixel in buf[start..start + row_bytes].chunks_exact(channels) {
            match color_type {
                png::ColorType::Grayscale => rgba.extend_from_slice(&[pixel[0], pixel[0], pixel[0], 255]),
                png::ColorType::GrayscaleAlpha => {
                    rgba.extend_from_slice(&[pixel[0], pixel[0], pixel[0], pixel[1]])
                }
                png::ColorType::Rgb => {
                    rgba.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255])
                }
                _ => rgba.extend_from_slice(pixel),
            }
        }
    }
    Some(rgba)
}

/// Hard ceiling on the pixel box of one image and on the pixels decoded from one PNG:
/// 8 Mi pixels is 32 MiB of RGBA, accepts a 4K screenshot (3840x2160 = 8.3M) and rejects the
/// 4000x4000 case that used to block the reader thread. It is the bound on the renderer's
/// per-frame work as well, so no size can make a frame take unbounded time.
pub const MAX_IMAGE_PIXELS: usize = 8 * 1024 * 1024;

/// Geometry a placement must respect: the integer cell metrics, the text-area width used when
/// both axes are `auto`, and the grid the image is being placed into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageBounds {
    /// Width of one cell in pixels.
    pub cell_width: usize,
    /// Height of one cell in pixels.
    pub cell_height: usize,
    /// Text-area width in pixels (the grid extent the renderer draws into).
    pub viewport_width: usize,
    /// Grid width in cells: a span wider than this is not on screen.
    pub grid_cols: usize,
    /// Grid height in rows: a span taller than this is not on screen.
    pub grid_rows: usize,
}

/// pi-tui caps an inline image at `min(terminal columns - 2, 60)` cells wide and at
/// `ceil(that * cell_width / cell_height)` rows tall (`pi-tui/dist/components/image.js:96-106`,
/// `dist/terminal-image.js:427-455`) *before* it emits `width=<n>;height=auto`. Since the emitted
/// width is the cell-ceiled one, deriving the height from it alone overshoots pi's reservation by
/// one row on a height-clamped (portrait) image, which shifts the whole frame down. Reproducing
/// the cap is what makes the rows this terminal reserves equal to the rows the client already
/// filled with blank lines.
const CLIENT_MAX_IMAGE_COLS: usize = 60;

/// Rows that client reserves for an automatically sized image in this grid: the cell ceiling of
/// its column cap, never more than the grid itself.
fn client_row_cap(bounds: ImageBounds) -> usize {
    if bounds.cell_width == 0 || bounds.cell_height == 0 {
        return 1;
    }
    let cols = bounds
        .grid_cols
        .saturating_sub(2)
        .clamp(1, CLIENT_MAX_IMAGE_COLS);
    cols.saturating_mul(bounds.cell_width)
        .div_ceil(bounds.cell_height)
        .max(1)
}

/// Derive the cell span and the pixel box of an image from what the client requested and the
/// terminal's integer cell metrics (S4).
///
/// - `Cells(n)` reserves `n` cells; `Cells(0)` is treated as `Auto`, because iTerm2 clients
///   send `width=0` to mean "derive it". A span larger than the grid is rejected, never clamped.
/// - An `Auto` axis is derived from the image's own aspect ratio with the same float arithmetic
///   pi uses (`ceil(height * (width_px / image_width) / cell_height)`), so the reserved rows
///   agree with the ones the emitting TUI already emitted blank lines for.
/// - The picture is fitted inside the reserved cell box with one uniform scale and centred, so
///   it can never spill into the rows reserved for the text that follows. Only
///   `preserveAspectRatio=0` with both axes explicit fills (and therefore stretches into) the box.
///
/// Returns `None` for any request that cannot be drawn safely: unknown metrics, an empty image,
/// a span outside the grid, or a pixel box past `MAX_IMAGE_PIXELS`. Nothing is clamped
/// silently: a dropped image leaves the grid and the cursor untouched.
pub fn place_image(
    image_width: usize,
    image_height: usize,
    width: CellSpan,
    height: CellSpan,
    preserve_aspect_ratio: bool,
    bounds: ImageBounds,
) -> Option<ImagePlacement> {
    let ImageBounds {
        cell_width,
        cell_height,
        viewport_width,
        grid_cols,
        grid_rows,
    } = bounds;
    if image_width == 0
        || image_height == 0
        || cell_width == 0
        || cell_height == 0
        || grid_cols == 0
        || grid_rows == 0
    {
        return None;
    }
    let explicit = |span: CellSpan| match span {
        CellSpan::Cells(n) if n > 0 => Some(n),
        _ => None,
    };
    let explicit_cols = explicit(width);
    let explicit_rows = explicit(height);
    // A span larger than the grid it was placed into is not drawable: reject it instead of
    // clamping, so the client's own row accounting is never silently contradicted.
    if explicit_cols.is_some_and(|cols| cols > grid_cols)
        || explicit_rows.is_some_and(|rows| rows > grid_rows)
    {
        return None;
    }

    // Caps for a *derived* axis. An explicit span is only bounded by the grid: the client asked
    // for those exact cells, so its aspect ratio is fitted inside them instead.
    let derived_cols_cap = grid_cols.min(CLIENT_MAX_IMAGE_COLS).max(1);
    let derived_rows_cap = client_row_cap(bounds).min(grid_rows).max(1);

    let image_w = image_width as f64;
    let image_h = image_height as f64;
    let cell_w = cell_width as f64;
    let cell_h = cell_height as f64;
    // pi derives the rows from the unrounded scale (`pi-tui/dist/terminal-image.js:432-441`),
    // not from the cell-rounded width, and the difference decides whether the image fits the
    // rows the client reserved.
    let rows_for_width = |target_width_px: usize| -> usize {
        let scaled_height = image_h * (target_width_px as f64 / image_w);
        ((scaled_height / cell_h).ceil() as usize).clamp(1, derived_rows_cap)
    };
    let cols_for_height = |target_height_px: usize| -> usize {
        let scaled_width = image_w * (target_height_px as f64 / image_h);
        ((scaled_width / cell_w).ceil() as usize).clamp(1, derived_cols_cap)
    };

    let (cols, rows) = match (explicit_cols, explicit_rows) {
        (Some(cols), Some(rows)) => (cols, rows),
        (Some(cols), None) => {
            let target_width_px = cols.checked_mul(cell_width)?;
            (cols, rows_for_width(target_width_px))
        }
        (None, Some(rows)) => {
            let target_height_px = rows.checked_mul(cell_height)?;
            (cols_for_height(target_height_px), rows)
        }
        (None, None) => {
            // Nothing was requested: use the text area's width and derive the rows.
            let cols = (viewport_width / cell_width).clamp(1, derived_cols_cap);
            let target_width_px = cols.checked_mul(cell_width)?;
            (cols, rows_for_width(target_width_px))
        }
    };
    if cols == 0 || rows == 0 || cols > grid_cols || rows > grid_rows {
        return None;
    }

    let box_width = cols.checked_mul(cell_width)?;
    let box_height = rows.checked_mul(cell_height)?;
    let (target_width, target_height, offset_x, offset_y) =
        if explicit_cols.is_some() && explicit_rows.is_some() && !preserve_aspect_ratio {
            (box_width, box_height, 0, 0)
        } else {
            let scale = f64::min(box_width as f64 / image_w, box_height as f64 / image_h);
            let target_width = ((image_w * scale).round() as usize).clamp(1, box_width);
            let target_height = ((image_h * scale).round() as usize).clamp(1, box_height);
            // A derived axis leaves less than one cell of slack, which is not worth centring:
            // the picture starts at the anchor. An explicit box is letterboxed and centred.
            if explicit_cols.is_some() && explicit_rows.is_some() {
                (
                    target_width,
                    target_height,
                    (box_width - target_width) / 2,
                    (box_height - target_height) / 2,
                )
            } else {
                (target_width, target_height, 0, 0)
            }
        };
    // The pixel box is what the renderer iterates every frame: it has its own hard budget, and
    // the multiplication is checked so no input can wrap it.
    let pixels = target_width.checked_mul(target_height)?;
    if pixels > MAX_IMAGE_PIXELS {
        return None;
    }
    Some(ImagePlacement {
        cols,
        rows,
        target_width,
        target_height,
        offset_x,
        offset_y,
    })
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
    /// Bands (start..=end) occupied by the scrollback indicator in the last frame,
    /// so moving or hiding it repaints only those bands instead of the full screen.
    pub indicator_span: Option<(usize, usize)>,
    pub selection: Option<Selection>,

    pub title: String,
    pub title_dirty: bool,
    /// Whole-frame invalidation flag: `true` means the next `take_dirty_rows` reports a
    /// full repaint instead of a per-row mask.
    pub full_redraw: bool,

    /// Reusable per-row dirty mask handed out by `take_dirty_rows`, one entry per row.
    #[allow(dead_code)] // consumed by the renderer in a follow-up change
    dirty_mask: Vec<bool>,
    /// Cursor/selection/offset seen at the last `take_dirty_rows`. Changes made outside
    /// this module (`parser.rs` writes `cursor` directly, `main.rs` owns `selection`)
    /// are folded into the mask by comparing against these instead of marking every
    /// write site.
    #[allow(dead_code)] // consumed by the renderer in a follow-up change
    observed_cursor: Cursor,
    #[allow(dead_code)] // consumed by the renderer in a follow-up change
    observed_selection: Option<Selection>,
    #[allow(dead_code)] // consumed by the renderer in a follow-up change
    observed_display_offset: usize,

    /// Queued bytes to send back to the PTY (e.g. DSR cursor position, DA1/DA2, OSC 10/11).
    pub pty_responses: Vec<u8>,
    /// Queued clipboard text from OSC 52.
    pub clipboard_write: Option<String>,

    /// Integer pixel metrics behind the `CSI 16 t` / `CSI 14 t` reports (S2).
    pub pixel_metrics: PixelMetrics,

    /// Parsed inline images waiting to be decoded and stored; filled by the OSC 1337 parser.
    pending_images: Vec<InlineImage>,

    /// Decoded inline images the renderer draws, oldest first, bounded by
    /// `image_memory_limit`.
    images: VecDeque<StoredImage>,
    /// Bytes currently held by `images` (pixels plus bookkeeping).
    image_memory_bytes: usize,
    /// Ceiling for `image_memory_bytes`; the oldest image is evicted first.
    image_memory_limit: usize,

    /// Theme foreground/background for OSC 10/11 color queries.
    pub theme_fg: Rgb,
    pub theme_bg: Rgb,

    /// OSC 133 command-status coloring: input span (absolute row, col) and scroll counter.
    lines_scrolled: i64,
    cmd_start: Option<(i64, usize)>,
    cmd_end: Option<(i64, usize)>,
    /// OSC 133 prompt span: from `A` (prompt starts) to `B` (input starts) the
    /// shell is drawing its prompt. Both `prompt_start` and `prompt_end` (absolute,
    /// scrollback + grid) are kept until `C`/`D` so a resize either mid-prompt or
    /// while sitting idle at the prompt leaves the prompt header rows whole.
    prompt_start: Option<usize>,
    prompt_end: Option<usize>,
    prompt_printing: bool,

    /// Last graphic character printed, for `CSI Ps b` (`REP`, part of xterm-256color).
    pub(crate) last_printed: Option<char>,
    /// When `DEC Mode 2026` synchronized output was entered, for the safety deadline.
    pub(crate) sync_started_at: Option<Instant>,
    /// True when the latest `process_bytes` chunk looked like the start of a TUI
    /// redraw (cursor hidden, erased, or jumped upward without restoring visibility
    /// yet), letting `pty-reader` coalesce a split write for up to 2 ms.
    pub(crate) redraw_in_flight: bool,

    apc_scanner: kitty::ApcScanner,
    kitty_store: kitty::KittyStore,
    /// Stored in `Option` so `process_bytes` can `take()` it without re-initializing
    /// a ~1.5 KiB `vte::Parser::new()` on the stack on every PTY read.
    vte_parser: Option<vte::Parser>,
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
            indicator_span: None,
            selection: None,
            title: String::from("Phantty"),
            title_dirty: false,
            full_redraw: true,
            dirty_mask: vec![false; rows],
            observed_cursor: cursor,
            observed_selection: None,
            observed_display_offset: 0,
            pty_responses: Vec::new(),
            clipboard_write: None,
            pixel_metrics: PixelMetrics::default(),
            pending_images: Vec::new(),
            images: VecDeque::new(),
            image_memory_bytes: 0,
            image_memory_limit: MAX_IMAGE_MEMORY_BYTES,
            theme_fg,
            theme_bg,
            lines_scrolled: 0,
            cmd_start: None,
            cmd_end: None,
            prompt_start: None,
            prompt_end: None,
            prompt_printing: false,
            last_printed: None,
            sync_started_at: None,
            redraw_in_flight: false,
            apc_scanner: kitty::ApcScanner::new(),
            kitty_store: kitty::KittyStore::new(),
            vte_parser: Some(vte::Parser::new()),
        }
    }

    fn default_tab_stops(cols: usize) -> Vec<bool> {
        (0..cols).map(|c| c > 0 && c % 8 == 0).collect()
    }

    /// Feed raw bytes from the PTY through the VTE parser.
    ///
    /// The chunk is cut after every OSC terminator (BEL or ST) so an inline image is decoded,
    /// placed and stored -- including its cursor advance -- before the bytes that follow the
    /// sequence are parsed. pi writes the image sequence in the middle of a frame and keeps
    /// writing the frame in the same write (`pi-tui/dist/components/image.js`, the iTerm2
    /// branch of `Image.render`; `pi-tui/dist/tui-main-screen.js:440`), so storing the image
    /// only once the whole chunk is parsed would position the rest of the frame over it.
    /// Cutting anywhere is safe: the vte parser keeps its state between `advance` calls.
    pub fn process_bytes(&mut self, bytes: &[u8]) {
        self.redraw_in_flight = false;
        // Temporarily move scanner & parser out to satisfy borrow checker cleanly with zero overhead
        let mut scanner = std::mem::take(&mut self.apc_scanner);
        let mut parser = self.vte_parser.take().unwrap_or_else(vte::Parser::new);

        scanner.scan(bytes, |event| match event {
            kitty::ApcEvent::Normal(normal) => {
                for segment in osc_terminated_segments(normal) {
                    if segment.is_empty() {
                        continue;
                    }
                    parser.advance(self, segment);
                    self.accept_pending_images();
                }
            }
            kitty::ApcEvent::Kitty(kitty_body) => {
                self.handle_kitty_graphics(kitty_body);
            }
        });

        self.vte_parser = Some(parser);
        self.apc_scanner = scanner;
    }

    fn handle_kitty_graphics(&mut self, body: &[u8]) {
        let (cmd, payload) = kitty::parse_kitty_command(body);

        match cmd.action {
            b'q' => {
                if cmd.quiet == 0 && cmd.id != 0 {
                    self.pty_responses
                        .extend_from_slice(format!("\x1b_Gi={};OK\x1b\\", cmd.id).as_bytes());
                }
            }
            b'd' => {
                let before = self.images.len();
                match cmd.delete {
                    b'a' => {
                        let alt = self.in_alt_screen;
                        self.retain_images(|img| !(img.kitty_id.is_some() && img.alt_screen == alt));
                    }
                    b'A' => {
                        self.retain_images(|img| img.kitty_id.is_none());
                        self.kitty_store.clear();
                    }
                    b'i' if cmd.id != 0 => {
                        self.retain_images(|img| img.kitty_id != Some(cmd.id));
                    }
                    b'I' if cmd.id != 0 => {
                        self.retain_images(|img| img.kitty_id != Some(cmd.id));
                        self.kitty_store.remove_upload(cmd.id);
                    }
                    _ => {}
                }
                if self.images.len() != before {
                    self.full_redraw = true;
                }
            }
            b'p' => {
                if cmd.id == 0 {
                    return;
                }
                let Some(uploaded) = self.kitty_store.get(cmd.id).cloned() else {
                    if cmd.quiet <= 1 {
                        self.pty_responses.extend_from_slice(
                            format!("\x1b_Gi={};ENOENT:image not found\x1b\\", cmd.id).as_bytes(),
                        );
                    }
                    return;
                };
                self.place_kitty_image(&uploaded, &cmd, self.cursor.row, self.cursor.col);
            }
            b'T' | b't' => {
                let Some((first_cmd, row, col, full_b64)) = self.kitty_store.accumulate_transmit(
                    cmd,
                    payload,
                    self.cursor.row,
                    self.cursor.col,
                ) else {
                    return;
                };
                let Some(uploaded) = kitty::decode_kitty_payload(&first_cmd, &full_b64) else {
                    if first_cmd.quiet <= 1 && first_cmd.id != 0 {
                        self.pty_responses.extend_from_slice(
                            format!("\x1b_Gi={};EINVAL:decode failed\x1b\\", first_cmd.id)
                                .as_bytes(),
                        );
                    }
                    return;
                };
                if first_cmd.id != 0 {
                    self.kitty_store.insert_upload(first_cmd.id, uploaded.clone());
                }
                if first_cmd.action == b'T' {
                    self.place_kitty_image(&uploaded, &first_cmd, row, col);
                }
                if first_cmd.quiet == 0 && first_cmd.id != 0 {
                    self.pty_responses
                        .extend_from_slice(format!("\x1b_Gi={};OK\x1b\\", first_cmd.id).as_bytes());
                }
            }
            _ => {}
        }
    }

    fn place_kitty_image(
        &mut self,
        uploaded: &kitty::KittyUploadedImage,
        cmd: &kitty::KittyCommand,
        row: usize,
        col: usize,
    ) {
        let bounds = ImageBounds {
            cell_width: self.pixel_metrics.cell_width,
            cell_height: self.pixel_metrics.cell_height,
            viewport_width: self.pixel_metrics.viewport_width,
            grid_cols: self.cols,
            grid_rows: self.rows,
        };
        let Some(decoded) = kitty::build_kitty_decoded_image(uploaded, cmd, bounds) else {
            return;
        };
        let placement_rows = decoded.placement.rows;
        let placement_cols = decoded.placement.cols;
        let stored = StoredImage {
            line: self.absolute_line(row.min(self.rows.saturating_sub(1))),
            col: col.min(self.cols.saturating_sub(1)),
            name: None,
            inline: true,
            pixels: decoded,
            alt_screen: self.in_alt_screen,
            kitty_id: Some(cmd.id),
        };
        let cost = stored.memory_bytes();
        self.image_memory_bytes += cost;
        self.images.push_back(stored);
        self.trim_images();
        if !cmd.no_move_cursor {
            self.cursor.pending_wrap = false;
            self.cursor.col = (col + placement_cols).min(self.cols.saturating_sub(1));
            self.cursor.row = (row + placement_rows.saturating_sub(1)).min(self.rows.saturating_sub(1));
        }
        self.full_redraw = true;
    }

    /// Drop the oldest scrollback line and keep primary-screen image anchors aligned
    /// with the shifted absolute line indices.
    /// Drop the oldest scrollback line, keeping the image anchors in step.
    /// Returns the evicted cell vector so the caller can recycle its allocation
    /// instead of allocating a fresh row for every scrolled line.
    fn evict_oldest_scrollback_line(&mut self) -> Option<Vec<Cell>> {
        let popped = self.scrollback.pop_front()?;
        if let Some(s) = &mut self.prompt_start {
            *s = s.saturating_sub(1);
        }
        if let Some(e) = &mut self.prompt_end {
            *e = e.saturating_sub(1);
        }
        // Keep active primary-screen selection anchored to its lines as line 0 evicts.
        if !self.in_alt_screen {
            if let Some(sel) = self.selection.as_mut() {
                if sel.start.line == 0 || sel.end.line == 0 {
                    self.selection = None;
                } else {
                    sel.start.line -= 1;
                    sel.end.line -= 1;
                }
            }
        }
        // A scrolled-up viewport keeps the same absolute lines when the offset is
        // incremented by the caller, so eviction does not force a full repaint:
        // only the scrollback indicator moves.
        if !self.images.is_empty() {
            let mut new_bytes = 0usize;
            self.images.retain_mut(|img| {
                let keep = if img.alt_screen {
                    true
                } else if img.line > 0 {
                    img.line -= 1;
                    true
                } else {
                    false
                };
                if keep {
                    new_bytes += img.memory_bytes();
                }
                keep
            });
            self.image_memory_bytes = new_bytes;
        }
        Some(popped)
    }

    fn retain_images<F>(&mut self, mut keep: F)
    where
        F: FnMut(&StoredImage) -> bool,
    {
        let mut new_bytes = 0usize;
        self.images.retain(|img| {
            let kept = keep(img);
            if kept {
                new_bytes += img.memory_bytes();
            }
            kept
        });
        self.image_memory_bytes = new_bytes;
    }

    /// If DEC Mode 2026 synchronized output is active and has not hit its safety
    /// timeout, returns the deadline at which the renderer should force a flush.
    /// `App::redraw` uses this to refuse painting a half-updated TUI frame even when
    /// a timer, mouse move, or focus event fires mid-update.
    pub fn sync_output_deadline(&self, now: Instant) -> Option<Instant> {
        if !self.modes.synchronized_output {
            return None;
        }
        let started = self.sync_started_at.unwrap_or(now);
        let deadline = started + SYNC_OUTPUT_TIMEOUT;
        if now < deadline {
            Some(deadline)
        } else {
            None
        }
    }

    /// True if the last `process_bytes` chunk appears to be mid-redraw (cursor hidden
    /// or screen repositioned/erased without completing yet).
    #[inline]
    pub fn redraw_in_flight(&self) -> bool {
        self.redraw_in_flight || !self.cursor.visible
    }

    /// Drain any pending responses that should be written back to the PTY.
    pub fn take_pty_responses(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pty_responses)
    }

    /// The inline images the renderer draws, oldest first.
    pub fn images(&self) -> &VecDeque<StoredImage> {
        &self.images
    }

    /// Lower (or raise) the memory ceiling of the image store; evicts at once when the new
    /// limit is already crossed. Only tests need to move it today: a real build always keeps
    /// the 64 MiB default.
    #[cfg(test)]
    pub fn set_image_memory_limit(&mut self, bytes: usize) {
        self.image_memory_limit = bytes;
        self.trim_images();
    }

    /// Viewport row where an anchored image starts, or `None` when no part of it is inside the
    /// viewport. The row is negative when the image starts above the viewport, so the caller
    /// clips the rows above it (S5: scrolling moves the image with the grid, and an image
    /// whose line scrolled out is not drawn).
    pub fn image_view_top(&self, line: usize, rows: usize) -> Option<isize> {
        if rows == 0 || self.rows == 0 {
            return None;
        }
        let view_top = if self.in_alt_screen {
            0
        } else {
            self.scrollback
                .len()
                .saturating_sub(self.display_offset.min(self.scrollback.len()))
        };
        let image_top = line as isize;
        let image_bottom = image_top + rows as isize;
        let view_bottom = view_top as isize + self.rows as isize;
        if image_bottom <= view_top as isize || image_top >= view_bottom {
            return None;
        }
        Some(image_top - view_top as isize)
    }

    /// Absolute line of a grid row, in the numbering `viewport_to_grid_point` uses: the
    /// scrollback length on the primary screen, and 0 on the alternate screen, which has no
    /// scrollback of its own.
    pub fn absolute_line(&self, row: usize) -> usize {
        let scrollback_len = if self.in_alt_screen {
            0
        } else {
            self.scrollback.len()
        };
        scrollback_len + row
    }

    /// Decode, place and store the images the parser queued, in arrival order.
    fn accept_pending_images(&mut self) {
        for image in std::mem::take(&mut self.pending_images) {
            self.store_image(image);
        }
    }

    /// Decode one parsed image and add it to the store (S4). Returns `false` -- and changes
    /// nothing at all -- when the payload is not a decodable PNG, the cell metrics are still
    /// unknown, or the image alone would cross the memory ceiling.
    pub fn store_image(&mut self, image: InlineImage) -> bool {
        let Some((width, height, rgba)) = decode_png(&image.bytes) else {
            return false;
        };
        let Some(placement) = place_image(
            width,
            height,
            image.width,
            image.height,
            image.preserve_aspect_ratio,
            ImageBounds {
                cell_width: self.pixel_metrics.cell_width,
                cell_height: self.pixel_metrics.cell_height,
                viewport_width: self.pixel_metrics.viewport_width,
                grid_cols: self.cols,
                grid_rows: self.rows,
            },
        ) else {
            return false;
        };
        let stored = StoredImage {
            line: self.absolute_line(image.row),
            col: image.col,
            name: image.name,
            inline: image.inline,
            pixels: DecodedImage {
                width,
                height,
                rgba: Arc::new(rgba),
                placement,
                source_rect: None,
            },
            alt_screen: self.in_alt_screen,
            kitty_id: None,
        };
        let cost = stored.memory_bytes();
        if cost > self.image_memory_limit {
            return false;
        }
        if stored.inline {
            // S5, from pi's own emission: the sequence sits on the image's LAST row. pi
            // reserves the rows with empty lines, moves up rows-1 to the image's first row and
            // draws, then keeps writing the frame with "\r\n" + the next line in the same
            // write (`pi-tui/dist/components/image.js`, the iTerm2 branch of `Image.render`).
            // So the cursor must end on the last row of the span: one row lower would push
            // the following text into the image, one row higher would open a gap.
            self.cursor.pending_wrap = false;
            self.cursor.row = (self.cursor.row + stored.pixels.placement.rows - 1).min(self.rows - 1);
            // The image covers the rows ending at the cursor: repaint all of them.
            let first = self
                .cursor
                .row
                .saturating_sub(stored.pixels.placement.rows.saturating_sub(1));
            for row in first..=self.cursor.row {
                if let Some(grid_row) = self.grid.get_mut(row) {
                    grid_row.dirty = true;
                }
            }
        }
        self.image_memory_bytes += cost;
        self.images.push_back(stored);
        self.trim_images();
        true
    }

    /// Evict the oldest images until the store fits its memory ceiling.
    fn trim_images(&mut self) {
        while self.image_memory_bytes > self.image_memory_limit {
            let Some(oldest) = self.images.pop_front() else {
                self.image_memory_bytes = 0;
                break;
            };
            self.image_memory_bytes = self.image_memory_bytes.saturating_sub(oldest.memory_bytes());
            // An evicted image disappears from the screen.
            self.full_redraw = true;
        }
    }

    /// Publish the integer pixel geometry the renderer actually uses: the cell size and the
    /// text-area extent (window minus padding, floored to whole cells). The window layer
    /// owns the real numbers, so it must call this on every grid resize and font change;
    /// otherwise the `CSI 16 t` / `CSI 14 t` reports would disagree with what is drawn.
    pub fn set_pixel_metrics(
        &mut self,
        cell_width: usize,
        cell_height: usize,
        viewport_width: usize,
        viewport_height: usize,
    ) {
        self.pixel_metrics = PixelMetrics {
            cell_width,
            cell_height,
            viewport_width,
            viewport_height,
        };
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
    #[allow(dead_code)]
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
                if !cell.flags().contains(CellFlags::WIDE_SPACER) {
                    line_str.push(cell.c());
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

    /// Extract all terminal text (scrollback + visible screen on primary screen,
    /// or visible screen on alternate screen), preserving soft-wrapped lines and
    /// trimming trailing blank rows at the bottom.
    pub fn all_text(&self) -> Option<String> {
        let sb_len = if self.in_alt_screen {
            0
        } else {
            self.scrollback.len()
        };
        let total = sb_len + self.rows;
        if total == 0 {
            return None;
        }

        let mut lines: Vec<(String, bool)> = Vec::with_capacity(total);
        for line_idx in 0..total {
            let cells: &[Cell] = if line_idx < sb_len {
                &self.scrollback[line_idx]
            } else {
                &self.grid[line_idx - sb_len].cells
            };
            let wrapped = cells
                .last()
                .map(|c| c.flags().contains(CellFlags::WRAPLINE))
                .unwrap_or(false);
            let mut line_str = String::with_capacity(cells.len());
            for cell in cells {
                if !cell.flags().contains(CellFlags::WIDE_SPACER) {
                    line_str.push(cell.c());
                }
            }
            lines.push((line_str, wrapped));
        }

        while let Some((last, _)) = lines.last() {
            if last.trim_end_matches(' ').is_empty() {
                lines.pop();
            } else {
                break;
            }
        }
        if lines.is_empty() {
            return None;
        }

        let len = lines.len();
        let mut out = String::new();
        for (idx, (line, wrapped)) in lines.into_iter().enumerate() {
            if wrapped && idx + 1 < len {
                out.push_str(&line);
            } else {
                out.push_str(line.trim_end_matches(' '));
                if idx + 1 < len {
                    out.push('\n');
                }
            }
        }
        if out.is_empty() { None } else { Some(out) }
    }

    /// Resize the terminal grid safely.
    pub fn resize(&mut self, new_cols: usize, new_rows: usize) {
        let new_cols = new_cols.max(1);
        let new_rows = new_rows.max(1);
        if new_cols == self.cols && new_rows == self.rows {
            return;
        }
        let cols_changed = new_cols != self.cols;
        self.cmd_start = None;
        self.cmd_end = None;
        let old_rows = self.rows;

        // S8/S12: a column change reflows the primary screen wherever it lives. While the
        // alternate screen owns the display, the primary grid is the hidden `alt_grid`,
        // so that one reflows (with its backed-up cursor) and the visible alternate grid
        // stays on the truncate/fill path below. S5: a vertical-only change moves whole
        // lines between the grid and scrollback so text survives shrink-then-grow.
        if cols_changed {
            let prompt_range = if self.prompt_printing {
                self.prompt_start
                    .map(|s| (s, self.scrollback.len() + self.cursor.row))
            } else if let (Some(s), Some(e)) = (self.prompt_start, self.prompt_end) {
                if s < e {
                    Some((s, e - 1))
                } else {
                    None
                }
            } else {
                None
            };
            let mapped_prompt;
            if self.in_alt_screen {
                // The primary grid is reflowed exactly once, here; the vertical
                // push/pull accounting is part of that pass, never run on top of it.
                mapped_prompt = Self::reflow_screen(
                    &mut self.scrollback,
                    self.scrollback_limit,
                    &mut self.alt_grid,
                    &mut self.main_cursor_backup,
                    self.cols,
                    new_cols,
                    new_rows,
                    &mut self.images,
                    &mut self.image_memory_bytes,
                    prompt_range,
                );
            } else {
                mapped_prompt = Self::reflow_screen(
                    &mut self.scrollback,
                    self.scrollback_limit,
                    &mut self.grid,
                    &mut self.cursor,
                    self.cols,
                    new_cols,
                    new_rows,
                    &mut self.images,
                    &mut self.image_memory_bytes,
                    prompt_range,
                );
            }
            if let Some((ms, me)) = mapped_prompt {
                self.prompt_start = Some(ms);
                if !self.prompt_printing && self.prompt_end.is_some() {
                    self.prompt_end = Some(me + 1);
                }
            }
        } else if new_rows < old_rows {
            let removed = old_rows - new_rows;
            // Push only as many top lines as the cursor needs to stay visible; the
            // rest come off the bottom, so nothing above the cursor is lost.
            // S4: on a not-yet-started grid the cursor sits on row 0, so this is 0 and
            // a startup shrink never fills the scrollback with blank lines.
            let push = if self.in_alt_screen || self.scrollback_limit == 0 {
                0
            } else {
                removed.min((self.cursor.row + 1).saturating_sub(new_rows))
            };
            if push > 0 {
                let pushed: Vec<Vec<Cell>> = self.grid.drain(0..push).map(|row| row.cells).collect();
                for mut cells in pushed {
                    fit_cells(&mut cells, new_cols);
                    trim_line_tail(&mut cells);
                    cells.shrink_to_fit();
                    if self.scrollback.len() >= self.scrollback_limit {
                        let _ = self.evict_oldest_scrollback_line();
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

        let was_full_screen_scroll = self.scroll_top == 0 && self.scroll_bottom + 1 == old_rows;

        self.cols = new_cols;
        self.rows = new_rows;

        // S6: keep a custom DECSTBM sub-region when it still fits, but always expand
        // the default full-screen scroll region to match the new row count so output
        // fills the whole window and overflows into scrollback.
        if was_full_screen_scroll
            || self.scroll_top > self.scroll_bottom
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

    /// Mark every row of both screens dirty: the next `take_dirty_rows` reports a full
    /// repaint.
    pub fn mark_all_dirty(&mut self) {
        for row in self.grid.iter_mut().chain(self.alt_grid.iter_mut()) {
            row.dirty = true;
        }
        self.full_redraw = true;
    }

    /// Consume the dirty-row mask for the visible screen.
    ///
    /// `None` means the whole frame must be repainted (a full repaint was requested or an
    /// external change invalidated it). Otherwise the slice holds one flag per row and is
    /// reused on the next call; each row's mark is cleared as it is consumed, so a change
    /// is reported exactly once.
    #[allow(dead_code)] // consumed by the renderer in a follow-up change
    pub fn take_dirty_rows(&mut self) -> Option<&[bool]> {
        self.reconcile_external_changes();
        if self.full_redraw {
            self.full_redraw = false;
            for row in &mut self.grid {
                row.dirty = false;
            }
            self.observe_current_state();
            return None;
        }
        self.dirty_mask.clear();
        self.dirty_mask
            .extend(self.grid.iter_mut().map(|row| std::mem::take(&mut row.dirty)));
        self.observe_current_state();
        Some(&self.dirty_mask)
    }

    /// Whether `row` would be repainted by the next `take_dirty_rows`. Unlike
    /// `take_dirty_rows` this never clears the marks.
    #[allow(dead_code)] // consumed by the renderer in a follow-up change
    pub fn is_dirty(&self, row: usize) -> bool {
        if self.full_redraw
            || self.selection != self.observed_selection
        {
            return true;
        }
        let Some(grid_row) = self.grid.get(row) else {
            return false;
        };
        if grid_row.dirty {
            return true;
        }
        let (prev, cur) = (self.observed_cursor, self.cursor);
        let cursor_changed = prev.row != cur.row
            || prev.col != cur.col
            || prev.visible != cur.visible
            || prev.style != cur.style;
        cursor_changed && (row == prev.row || row == cur.row)
    }

    /// Fold changes made outside this module into the dirty state: `parser.rs` moves
    /// `cursor` directly and `main.rs` owns `selection`, so they are compared against
    /// what the last consumer saw instead of being marked at every write site.
    #[allow(dead_code)] // consumed by the renderer in a follow-up change
    fn reconcile_external_changes(&mut self) {
        if self.selection != self.observed_selection {
            self.full_redraw = true;
        }
        let (prev, cur) = (self.observed_cursor, self.cursor);
        let cursor_changed = prev.row != cur.row
            || prev.col != cur.col
            || prev.visible != cur.visible
            || prev.style != cur.style;
        if cursor_changed {
            for row in [prev.row, cur.row] {
                if let Some(grid_row) = self.grid.get_mut(row) {
                    grid_row.dirty = true;
                }
            }
        }
    }

    #[allow(dead_code)] // consumed by the renderer in a follow-up change
    fn observe_current_state(&mut self) {
        self.observed_cursor = self.cursor;
        self.observed_selection = self.selection;
        self.observed_display_offset = self.display_offset;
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
        old_cols: usize,
        new_cols: usize,
        new_rows: usize,
        images: &mut VecDeque<StoredImage>,
        image_memory_bytes: &mut usize,
        prompt_range: Option<(usize, usize)>,
    ) -> Option<(usize, usize)> {
        let new_cols = new_cols.max(1);
        let new_rows = new_rows.max(1);
        let scrollback_len = scrollback.len();
        let cursor_row_abs = scrollback_len + cursor.row;

        // 1. Join the soft-wrapped rows into logical lines, locating the cursor on it.
        //    `old_rows` remembers, for every old absolute row, the logical line it joined
        //    and its offset inside it, so an image anchor can be carried across (S4).
        let mut lines: Vec<Vec<Cell>> = Vec::with_capacity(scrollback_len + grid.len());
        let mut old_rows: Vec<(usize, usize)> = Vec::with_capacity(scrollback_len + grid.len());
        let mut cursor_line = 0usize;
        let mut cursor_offset = 0usize;
        let mut current: Vec<Cell> = Vec::new();
        let mut rows_in_current_line = 0usize;
        // A logical line is re-split at the new width only when it is a soft-wrapped
        // line (joined from several rows), or a row whose cursor rests on its last
        // cell in the pending-wrap state. A hard newline row that merely filled the
        // old width (a shell prompt box, a status bar, a padded dashboard line) keeps
        // its single row and is truncated instead: splitting it would add rows the
        // application does not know about, and its cursor-up/erase on SIGWINCH would
        // then leave the split head behind as a ghost copy of the prompt.
        let mut line_splitable: Vec<bool> = Vec::with_capacity(scrollback_len + grid.len());
        let mut cursor_pending_row = false;
        let mut prompt_protected = false;
        let mut pinned_hard = false;
        {
            let rows = scrollback
                .iter()
                .map(|cells| cells.as_slice())
                .chain(grid.iter().map(|row| row.cells.as_slice()));
            for (idx, cells) in rows.enumerate() {
                // Every row the shell printed between OSC 133 A and B belongs to the
                // prompt being drawn; while that print is in flight or idle at the
                // prompt none of those rows may be split by a resize.
                prompt_protected = prompt_protected
                    || prompt_range.is_some_and(|(s, e)| idx >= s && idx <= e);
                if rows_in_current_line == 0 {
                    pinned_hard = row_no_reflow(cells);
                }
                let offset_in_line = current.len();
                old_rows.push((lines.len(), rows_in_current_line));
                rows_in_current_line += 1;
                cursor_pending_row = idx == cursor_row_abs && cursor.col + 1 == old_cols;
                // The marker is re-derived per produced row, so drop it while copying.
                current.extend(cells.iter().map(|cell| {
                    let mut cell = *cell;
                    cell.remove_flag(CellFlags::WRAPLINE);
                    cell.set_no_reflow(false);
                    cell
                }));
                if idx == cursor_row_abs {
                    cursor_line = lines.len();
                    cursor_offset = offset_in_line + cursor.col;
                }
                if !row_is_wrapped(cells) {
                    trim_line_tail(&mut current);
                    // A width-filling prompt/status row normally stops 1-3 cells short
                    // of the old right edge (shells leave trailing margin or spaces to
                    // avoid autowrap, and `trim_line_tail` strips trailing spaces).
                    let right_margin = if old_cols >= 20 { 3 } else { 1 };
                    let indented_hard = rows_in_current_line == 1
                        && !cursor_pending_row
                        && current
                            .first()
                            .is_some_and(|cell| cell.c() == ' ' && cell.bg() == Color::DefaultBg)
                        && current.len() > new_cols;
                    let full_width_hard = rows_in_current_line == 1
                        && !cursor_pending_row
                        && current.len() >= old_cols.saturating_sub(right_margin);
                    let box_rule_hard = rows_in_current_line == 1
                        && !cursor_pending_row
                        && is_box_rule_row(&current);
                    let pinned_single = rows_in_current_line == 1 && !cursor_pending_row && pinned_hard;
                    let keep_whole = full_width_hard
                        || indented_hard
                        || box_rule_hard
                        || pinned_single
                        || prompt_protected;
                    lines.push(std::mem::take(&mut current));
                    line_splitable.push(!keep_whole);
                    prompt_protected = false;
                    pinned_hard = false;
                    rows_in_current_line = 0;
                }
            }
        }
        if !current.is_empty() {
            trim_line_tail(&mut current);
            let right_margin = if old_cols >= 20 { 3 } else { 1 };
            let indented_hard = rows_in_current_line == 1
                && !cursor_pending_row
                && current
                    .first()
                    .is_some_and(|cell| cell.c() == ' ' && cell.bg() == Color::DefaultBg)
                && current.len() > new_cols;
            let full_width_hard = rows_in_current_line == 1
                && !cursor_pending_row
                && current.len() >= old_cols.saturating_sub(right_margin);
            let box_rule_hard = rows_in_current_line == 1
                && !cursor_pending_row
                && is_box_rule_row(&current);
            let pinned_single = rows_in_current_line == 1 && !cursor_pending_row && pinned_hard;
            let keep_whole = full_width_hard
                || indented_hard
                || box_rule_hard
                || pinned_single
                || prompt_protected;
            lines.push(current);
            line_splitable.push(!keep_whole);
        }

        // 2. Re-split every logical line at the new width.
        let mut visual: Vec<Vec<Cell>> = Vec::with_capacity(lines.len() + new_rows);
        let mut line_base: Vec<usize> = Vec::with_capacity(lines.len());
        let mut line_rows: Vec<usize> = Vec::with_capacity(lines.len());
        let mut cursor_base = 0usize;
        let mut cursor_rows = 0usize;
        for (line_idx, line) in lines.iter().enumerate() {
            let base = visual.len();
            line_base.push(base);
            if line_splitable[line_idx] {
                let mut start = 0usize;
                loop {
                    let mut end = (start + new_cols).min(line.len());
                    // Never split a wide pair: both halves go to the next row instead.
                    if end < line.len()
                        && end - start >= 2
                        && line[end - 1].flags().contains(CellFlags::WIDE_CHAR)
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
            } else {
                // Hard row: keep one row, cut at the new right edge, and retain the
                // fixed-width marker so a later widen -> narrow still keeps it whole.
                let mut cells: Vec<Cell> = line.iter().take(new_cols).copied().collect();
                fit_cells(&mut cells, new_cols);
                if !line.is_empty() {
                    set_row_no_reflow(&mut cells, true);
                }
                visual.push(cells);
            }
            let rows_in_line = visual.len() - base;
            line_rows.push(rows_in_line);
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
        if !line_splitable[cursor_line]
            || prompt_range.is_some_and(|(s, e)| cursor_row_abs >= s && cursor_row_abs <= e)
        {
            // This row was kept as a single truncated row (mid-prompt or fixed-width),
            // so the cursor must stay on its row instead of advancing to `cursor_base + 1`.
            cursor_visual = cursor_base;
            cursor_col = cursor_offset.min(new_cols - 1);
        } else if line_len == 0 {
            // S4: an empty line has no text to sit after, so the cursor keeps its
            // column on that same (blank) row. Asking whether a following row exists
            // would answer yes on a fresh grid -- every row below is blank -- and park
            // the cursor one row down, which is exactly the startup cursor shift.
            cursor_visual = cursor_base;
            cursor_col = cursor_offset.min(new_cols - 1);
        } else if cursor_offset < line_len {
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
        //
        // S3: nothing is dropped. The window is the tail of the document, unless the
        // cursor sits above it: then the window starts on the cursor so it stays on its
        // text. Every row outside the window goes to scrollback (respecting its cap):
        // the rows before it in order, and the rows after it at the front. Scrollback
        // only sits above the viewport, so the rows after the cursor have no place after
        // it; parking them at the front keeps the history the user scrolls into next to
        // the screen. The cap evicts from the front, as everywhere else, so those parked
        // rows are the first to go when it is full.
        let tail_start = (start + new_rows).min(total);
        let tail: Vec<Vec<Cell>> = visual.split_off(tail_start);
        let mut new_scrollback: VecDeque<Vec<Cell>> = VecDeque::new();
        let push_bounded = |scrollback: &mut VecDeque<Vec<Cell>>, mut cells: Vec<Cell>| {
            if scrollback_limit == 0 {
                // Scrollback disabled: the overflow is simply discarded.
                return;
            }
            if scrollback.len() >= scrollback_limit {
                scrollback.pop_front();
            }
            trim_line_tail(&mut cells);
            cells.shrink_to_fit();
            scrollback.push_back(cells);
        };
        for cells in tail {
            push_bounded(&mut new_scrollback, cells);
        }
        for cells in visual.drain(..start) {
            push_bounded(&mut new_scrollback, cells);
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

        // S4: carry every primary-screen image anchor across the reflow. An old row maps
        // to the first visual row its logical line produced for it; when a line is split
        // differently that is an approximation -- the anchor keeps the start of its old
        // row, not the exact cell -- but it stays attached to the same content and always
        // lands inside the new document. An anchor evicted by the scrollback cap goes
        // with its line, exactly like scrollback eviction does elsewhere.
        let new_scrollback_len = new_scrollback.len();
        let tail_len = total - tail_start;
        let dropped = tail_len + start - new_scrollback_len;
        let document_rows = new_scrollback_len + new_rows;
        images.retain_mut(|image| {
            if image.alt_screen {
                // The alternate grid is truncated, never reflowed, and its images are
                // addressed by grid row; leave them alone.
                return true;
            }
            if old_rows.is_empty() {
                image.line = image.line.min(document_rows.saturating_sub(1));
                return true;
            }
            let old = image.line.min(old_rows.len() - 1);
            let (line_idx, row_offset) = old_rows[old];
            let base = line_base[line_idx];
            let rows_in_line = line_rows[line_idx].max(1);
            let visual_row =
                (base + row_offset.min(rows_in_line - 1)).min(total.saturating_sub(1));
            let position = if visual_row >= tail_start {
                visual_row - tail_start
            } else if visual_row < start {
                tail_len + visual_row
            } else {
                image.line = (new_scrollback_len + (visual_row - start))
                    .min(document_rows.saturating_sub(1));
                return true;
            };
            if position < dropped {
                return false;
            }
            image.line = position - dropped;
            true
        });
        *image_memory_bytes = images.iter().map(|image| image.memory_bytes()).sum();

        let map_old_row = |old: usize| -> usize {
            if old_rows.is_empty() {
                return old.min(document_rows.saturating_sub(1));
            }
            let old = old.min(old_rows.len() - 1);
            let (line_idx, row_offset) = old_rows[old];
            let base = line_base[line_idx];
            let rows_in_line = line_rows[line_idx].max(1);
            let visual_row =
                (base + row_offset.min(rows_in_line - 1)).min(total.saturating_sub(1));
            let index = if visual_row >= tail_start {
                let p = visual_row - tail_start;
                if p < dropped { None } else { Some(p - dropped) }
            } else if visual_row < start {
                let p = tail_len + visual_row;
                if p < dropped { None } else { Some(p - dropped) }
            } else {
                Some(new_scrollback_len + (visual_row - start))
            };
            index.unwrap_or(0).min(document_rows.saturating_sub(1))
        };
        let mapped_prompt = prompt_range.map(|(old_s, old_e)| (map_old_row(old_s), map_old_row(old_e)));
        *scrollback = new_scrollback;
        *grid = new_grid;
        cursor.row = cursor_visual.saturating_sub(start).min(new_rows - 1);
        cursor.col = cursor_col.min(new_cols - 1);
        mapped_prompt
    }

    // === Internal grid manipulation helpers used by parser.rs ===

    #[inline]
    pub(crate) fn blank_cell(&self) -> Cell {
        Cell::blank_with_bg(self.template.bg())
    }

    /// Clean up wide-char half when overwriting a single cell.
    fn clear_wide_overlap(&mut self, row: usize, col: usize) {
        let flags = self.grid[row].cells[col].flags();
        if flags.contains(CellFlags::WIDE_CHAR) && col + 1 < self.cols {
            self.grid[row].cells[col + 1] = self.blank_cell();
        } else if flags.contains(CellFlags::WIDE_SPACER) && col > 0 {
            self.grid[row].cells[col - 1] = self.blank_cell();
        }
    }

    pub(crate) fn put_char(&mut self, c: char) {
        // Fast path: 99%+ of terminal output is printable ASCII (always 1 column).
        let code = c as u32;
        let width = if (0x20..0x7F).contains(&code) {
            1
        } else {
            unicode_width::UnicodeWidthChar::width(c).unwrap_or(0)
        };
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
        cell.set_c(c);
        self.last_printed = Some(c);
        cell.remove_flag(CellFlags::WIDE_CHAR);
        cell.remove_flag(CellFlags::WIDE_SPACER);
        if width == 2 {
            cell.insert_flag(CellFlags::WIDE_CHAR);
        }
        self.grid[row].cells[col] = cell;

        if width == 2 && col + 1 < self.cols {
            self.clear_wide_overlap(row, col + 1);
            let mut spacer = self.template;
            spacer.set_c(' ');
            spacer.remove_flag(CellFlags::WIDE_CHAR);
            spacer.insert_flag(CellFlags::WIDE_SPACER);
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

    /// OSC 133 semantic prompt marks: `B` = input starts, `C` = command runs,
    /// `D;code` = finished. The typed command is tinted green (exit 0) or red.
    pub(crate) fn semantic_mark(&mut self, kind: u8, code: Option<i32>) {
        if self.in_alt_screen {
            return;
        }
        let here = (self.lines_scrolled + self.cursor.row as i64, self.cursor.col);
        match kind {
            b'A' => {
                self.cmd_start = None;
                self.cmd_end = None;
                self.prompt_start = Some(self.scrollback.len() + self.cursor.row);
                self.prompt_end = None;
                self.prompt_printing = true;
            }
            b'B' => {
                self.cmd_start = Some(here);
                self.prompt_printing = false;
                let end = self.scrollback.len() + self.cursor.row;
                self.prompt_end = Some(end);
                // Permanently tag all prompt header rows (`prompt_start..end`) as
                // fixed-width (`NO_REFLOW`) so historical prompts above prior commands
                // never wrap onto two rows even after widen -> narrow resizes.
                if let Some(start) = self.prompt_start {
                    let sb_len = self.scrollback.len();
                    for abs in start..end {
                        if abs < sb_len {
                            if let Some(row) = self.scrollback.get_mut(abs) {
                                set_row_no_reflow(row, true);
                            }
                        } else if let Some(row) = self.grid.get_mut(abs - sb_len) {
                            set_row_no_reflow(&mut row.cells, true);
                        }
                    }
                }
            }
            b'C' => {
                self.prompt_printing = false;
                self.prompt_start = None;
                self.prompt_end = None;
                if self.cmd_start.is_some() {
                    self.cmd_end = Some(here);
                }
            }
            b'D' => {
                self.prompt_printing = false;
                self.prompt_start = None;
                self.prompt_end = None;
                if let (Some(start), Some(end)) = (self.cmd_start.take(), self.cmd_end.take()) {
                    let color = Color::Indexed(if code.unwrap_or(0) == 0 { 2 } else { 1 });
                    self.tint_span(start, end, color);
                }
            }
            _ => {}
        }
    }

    fn tint_span(&mut self, start: (i64, usize), end: (i64, usize), color: Color) {
        let cols = self.cols;
        let first = start.0 * cols as i64 + start.1 as i64;
        let last = end.0 * cols as i64 + end.1 as i64;
        for pos in first..last {
            let (abs, col) = (pos.div_euclid(cols as i64), pos.rem_euclid(cols as i64) as usize);
            let rel = abs - self.lines_scrolled;
            let cells: &mut Vec<Cell> = if rel >= 0 {
                match self.grid.get_mut(rel as usize) {
                    Some(r) => {
                        r.dirty = true;
                        &mut r.cells
                    }
                    None => continue,
                }
            } else {
                let idx = self.scrollback.len() as i64 + rel;
                if idx < 0 {
                    continue;
                }
                match self.scrollback.get_mut(idx as usize) {
                    Some(c) => c,
                    None => continue,
                }
            };
            if let Some(cell) = cells.get_mut(col) {
                if cell.c() != ' ' {
                    cell.set_fg(color);
                }
            }
        }
        self.full_redraw = true;
    }

    /// Hard line feed (LF / VT / FF / IND / NEL): the row being left ends the logical
    /// line, so it drops the soft-wrap marker before the cursor moves on (S8).
    pub(crate) fn linefeed(&mut self) {
        let row = self.cursor.row;
        let changed = row_is_wrapped(&self.grid[row].cells);
        set_row_wrapped(&mut self.grid[row].cells, false);
        if changed {
            self.grid[row].dirty = true;
        }
        self.advance_row();
    }

    /// Autowrap continuation: the row being left continues into the next one, so it
    /// keeps the soft-wrap marker that lets a later reflow join the two rows (S8).
    fn wrap_linefeed(&mut self) {
        let row = self.cursor.row;
        let changed = !row_is_wrapped(&self.grid[row].cells);
        set_row_wrapped(&mut self.grid[row].cells, true);
        if changed {
            self.grid[row].dirty = true;
        }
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

        if !self.in_alt_screen && top == 0 && bottom == self.rows - 1 {
            self.lines_scrolled += n as i64;
        }

        if save_to_scrollback {
            for r in top..(top + n) {
                let recycled = if self.scrollback.len() >= self.scrollback_limit {
                    self.evict_oldest_scrollback_line()
                } else {
                    None
                };
                let evicted = recycled.is_some();
                // Trim trailing default blank cells before storing in scrollback:
                // cuts scrollback RAM by ~4-6x on wide terminals while keeping the
                // full-width grid row allocation in-place (zero grid reallocations).
                // Note: soft-wrapped rows carry `WRAPLINE` on their last cell, so
                // `*cell == Cell::default()` is false and the marker is preserved.
                let src = &self.grid[r].cells;
                let mut trimmed_len = src.len();
                while trimmed_len > 0 && src[trimmed_len - 1].is_default_blank() {
                    trimmed_len -= 1;
                }
                let archived = if trimmed_len == 0 {
                    Vec::new()
                } else if let Some(mut buf) = recycled {
                    buf.clear();
                    if buf.capacity() > trimmed_len.saturating_mul(2).max(32) {
                        buf = Vec::with_capacity(trimmed_len);
                    }
                    buf.extend_from_slice(&src[..trimmed_len]);
                    buf
                } else {
                    src[..trimmed_len].to_vec()
                };
                self.scrollback.push_back(archived);
                if self.display_offset > 0 {
                    if self.display_offset < self.scrollback.len() {
                        self.display_offset += 1;
                    } else if evicted {
                        // Pinned at the oldest scrollback line while it was evicted:
                        // visible content shifted, so force a full repaint.
                        self.full_redraw = true;
                    }
                }
                self.grid[r].clear(blank);
            }
            self.grid[top..=bottom].rotate_left(n);
        } else {
            for r in top..(top + n) {
                self.grid[r].clear(blank);
            }
            self.grid[top..=bottom].rotate_left(n);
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

        self.grid[top..=bottom].rotate_right(n);
        for r in top..(top + n) {
            self.grid[r].clear(blank);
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
                // Entire display: also clear visible images on the current screen
                // (keeping uploaded Kitty data so placement-only reuse never breaks).
                for r in 0..self.rows {
                    self.grid[r].clear(blank);
                }
                let alt = self.in_alt_screen;
                let sb_len = self.scrollback.len();
                self.retain_images(|img| {
                    if alt {
                        !img.alt_screen
                    } else {
                        img.alt_screen || img.line < sb_len
                    }
                });
                self.full_redraw = true;
            }
            3 => {
                // Clear scrollback buffer (xterm extension) and drop/shift primary images.
                let old_sb = self.scrollback.len();
                self.scrollback.clear();
                self.display_offset = 0;
                if old_sb > 0 {
                    let mut new_bytes = 0usize;
                    self.images.retain_mut(|img| {
                        let keep = if img.alt_screen {
                            true
                        } else if img.line >= old_sb {
                            img.line -= old_sb;
                            true
                        } else {
                            false
                        };
                        if keep {
                            new_bytes += img.memory_bytes();
                        }
                        keep
                    });
                    self.image_memory_bytes = new_bytes;
                }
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
            // Purge any stale alt-screen images left behind if a previous fullscreen app
            // terminated abnormally without deleting its placements.
            self.retain_images(|img| !img.alt_screen);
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
        // A full reset blanks the screen, so the images drawn on it must not outlive it --
        // including the ones still queued from the segment being parsed, which are
        // accepted right after this reset returns.
        self.images.clear();
        self.pending_images.clear();
        self.image_memory_bytes = 0;
        self.kitty_store.clear();
        self.apc_scanner.reset();
        self.last_printed = None;
        self.sync_started_at = None;
        self.redraw_in_flight = false;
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
        self.template.set_fg(Color::DefaultFg);
        self.template.set_bg(Color::DefaultBg);
        self.template.set_flags(CellFlags::NONE);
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
        t.grid[row].cells.iter().map(|c| c.c()).collect()
    }

    fn scrollback_line(t: &Terminal, row: usize) -> String {
        t.scrollback[row].iter().map(|c| c.c()).collect()
    }

    fn row_wrapped(t: &Terminal, row: usize) -> bool {
        row_is_wrapped(&t.grid[row].cells)
    }

    fn scrollback_wrapped(t: &Terminal, row: usize) -> bool {
        row_is_wrapped(&t.scrollback[row])
    }

    fn spacer_cell() -> Cell {
        let mut cell = Cell::default();
        cell.insert_flag(CellFlags::WIDE_SPACER);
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
    fn a_resize_mid_prompt_print_keeps_the_box_row_whole() {
        // The shell prints its prompt between OSC 133 A and B. The box row fills the
        // old width exactly, so its last character leaves the cursor in pending wrap
        // on that very row. A resize landing before the following CRLF must keep the
        // row whole: splitting it would desync the shell's row count and drift one
        // blank row lower on every later resize.
        let mut t = make_term(20, 8);
        t.process_bytes(b"\x1b]133;A\x07");
        t.process_bytes(b"===================="); // 20 cells: pending wrap on row 0
        assert!(t.cursor.pending_wrap);
        assert_eq!((t.cursor.row, t.cursor.col), (0, 19));

        t.resize(10, 8);
        assert_eq!(grid_line(&t, 0).trim_end(), "==========");
        assert_eq!(grid_line(&t, 1).trim_end(), "");
        assert_eq!((t.cursor.row, t.cursor.col), (0, 9));
        assert!(!row_wrapped(&t, 0));

        // The rest of the prompt lands on the next row and later redraws stay put.
        t.process_bytes(b"\r\n\x1b]133;B\x07\r\n\x1b]133;A\x07");
        assert_eq!(t.cursor.row, 2);
        t.resize(20, 8);
        t.resize(10, 8);
        assert_eq!(grid_line(&t, 0).trim_end(), "==========");
        assert_eq!(grid_line(&t, 1).trim_end(), "");
        assert_eq!(t.cursor.row, 2);
    }

    #[test]
    fn narrow_keeps_a_full_width_hard_row_whole_instead_of_splitting_it() {
        // The shell's prompt box: a hard-newline row that filled the old width exactly.
        // bash/ble count prompt rows and, on SIGWINCH, move up 2 rows and erase; if the
        // box row had been split into several rows, the head stays behind as a ghost copy.
        // Starship fills to width - 1 (the last column stays free to avoid autowrap).
        let mut t = make_term(12, 6);
        t.process_bytes(b"===========\r\n> ");
        assert_eq!(grid_line(&t, 0).trim_end(), "===========");
        assert_eq!(grid_line(&t, 1).trim_end(), ">");

        t.resize(6, 6);
        assert_eq!(grid_line(&t, 0).trim_end(), "======");
        assert_eq!(grid_line(&t, 1).trim_end(), ">");
        assert!(!row_wrapped(&t, 0), "a truncated hard row is not a soft wrap");
        let copies = (0..t.rows)
            .filter(|r| grid_line(&t, *r).trim_end() == "======")
            .count();
        assert_eq!(copies, 1, "no duplicated prompt row after narrowing");
    }

    #[test]
    fn narrow_while_idle_at_osc133_prompt_leaves_no_ghost_row_on_redraw() {
        // Multi-line Starship-style prompt between OSC 133 A and B whose top box row
        // stops a few cells short of the right edge (margin / trailing space). Once B
        // has been received the shell is idle at the input row; narrowing must still
        // keep the prompt header rows whole so ble.sh's cursor-up + erase on SIGWINCH
        // erases the entire previous prompt without leaving a ghost copy behind.
        let mut t = make_term(60, 10);
        t.process_bytes(b"\x1b]133;A\x07\r\n");
        let box_row = format!("+- > USER {} Wed 23 Dec 19:08 +", "-".repeat(25));
        assert!(box_row.len() < 60 - 3, "box row stops well short of old_cols");
        t.process_bytes(box_row.as_bytes());
        t.process_bytes(b"\r\n+- > \x1b]133;B\x07");
        assert_eq!(t.cursor.row, 2);

        // Two consecutive narrowings while idle at the prompt.
        t.resize(45, 10);
        assert_eq!(t.cursor.row, 2, "box row must not split and push cursor down");
        assert!(!row_wrapped(&t, 1));
        t.resize(35, 10);
        assert_eq!(t.cursor.row, 2, "repeated narrowing keeps prompt rows aligned");
        assert!(!row_wrapped(&t, 1));

        // Simulate ble.sh `redraw-prev` on SIGWINCH: move up 1 row to the box row,
        // clear to end of screen, and redraw at the new width.
        t.process_bytes(b"\x1b[1A\r\x1b[J+- > USER --- 19:08 +\r\n+- > ");
        let prompt_rows = (0..t.rows)
            .filter(|&r| grid_line(&t, r).starts_with("+- > USER"))
            .count();
        assert_eq!(prompt_rows, 1, "no ghost prompt header left behind");
    }

    #[test]
    fn scrollback_trims_trailing_blanks_and_updates_selection_and_pinned_view_on_eviction() {
        let mut t = make_term_with_limit(80, 3, 2);
        // Push short lines into scrollback: trailing default blanks must be trimmed.
        t.process_bytes(b"aa\r\nbb\r\ncc\r\ndd\r\n");
        assert_eq!(t.scrollback.len(), 2);
        assert_eq!(t.scrollback[0].len(), 2, "trailing default cells trimmed in scrollback");
        assert_eq!(t.scrollback[1].len(), 2);

        // Selection on scrollback line 1 shifts to line 0 when line 0 is evicted.
        t.selection = Some(Selection {
            start: GridPoint { line: 1, col: 0 },
            end: GridPoint { line: 1, col: 1 },
        });
        // Pin viewport at the oldest scrollback line (offset == scrollback_limit).
        t.display_offset = 2;
        t.full_redraw = false;
        t.process_bytes(b"ee\r\n");
        assert_eq!(
            t.selection,
            Some(Selection {
                start: GridPoint { line: 0, col: 0 },
                end: GridPoint { line: 0, col: 1 },
            })
        );
        assert!(
            t.full_redraw,
            "evicting the oldest line while pinned at top must force a redraw"
        );
    }

    #[test]
    fn dec_2026_deadline_and_redraw_in_flight_protect_atomic_tui_frames() {
        let mut t = make_term(40, 6);
        let now = Instant::now();
        assert!(t.sync_output_deadline(now).is_none());
        assert!(!t.redraw_in_flight());

        // Entering DEC 2026 arms the deadline so App::redraw refuses half-drawn frames.
        t.process_bytes(b"\x1b[?2026h\x1b[?25l\x1b[2Kframe");
        let deadline = t
            .sync_output_deadline(Instant::now())
            .expect("DEC 2026 must hold rendering until closed or timed out");
        assert!(t.sync_output_deadline(deadline).is_none(), "safety deadline expires");
        assert!(t.redraw_in_flight());

        // Closing DEC 2026 and restoring cursor clears both guards immediately.
        t.process_bytes(b"\x1b[?25h\x1b[?2026l");
        assert!(t.sync_output_deadline(Instant::now()).is_none());
        assert!(!t.redraw_in_flight());

        // Plain typing never arms redraw_in_flight (zero added keystroke latency).
        t.process_bytes(b"a");
        assert!(!t.redraw_in_flight());
    }

    #[test]
    fn csi_rep_repeats_preceding_graphic_character() {
        let mut t = make_term(20, 3);
        t.process_bytes(b"A\x1b[4b!");
        assert_eq!(grid_line(&t, 0).trim_end(), "AAAAA!");
    }

    #[test]
    fn historical_prompt_never_splits_after_widen_then_narrow() {
        // Reproduces top_prompt.png: user ran `ls` at 120 cols (prompt 21:33),
        // widened the terminal to 180 cols (so prompt 21:33 is now shorter than
        // old_cols - 3), and then narrowed to 80 cols. Both OSC-133 tagged prompts
        // and box-rule prompts must truncate on 1 row instead of wrapping onto 2.
        let mut t = make_term(120, 20);
        let top_120 = format!(
            "┌─ > Y0KONAD  DIR ~  {}  Wed 23 Dec  21:33 ─┐",
            "─".repeat(77)
        );
        assert_eq!(top_120.chars().count(), 120);
        t.process_bytes(b"\x1b]133;A\x07\r\r\n");
        t.process_bytes(top_120.as_bytes());
        t.process_bytes(b"\r\r\n\xe2\x94\x94\xe2\x94\x80 > \x1b]133;B\x07ls\r\n\x1b]133;C\x07Applications/\r\nTotal: 1\r\n\x1b]133;D;0\x07");

        // Second (active) prompt at 120 cols
        t.process_bytes(b"\x1b]133;A\x07\r\r\n");
        t.process_bytes(top_120.as_bytes());
        t.process_bytes(b"\r\r\n\xe2\x94\x94\xe2\x94\x80 > \x1b]133;B\x07");
        let cursor_row_before = t.cursor.row;

        // Widen 120 -> 180, then animate narrow 180 -> 150 -> 120 -> 90 -> 80
        // (simulating debounced niri resize where PTY SIGWINCH fires once at 80).
        for cols in [180, 150, 120, 90, 80] {
            t.resize(cols, 20);
        }

        // Historical prompt at row 1 stays on 1 row; row 2 is still `└─ > ls`, never a wrapped tail!
        assert!(grid_line(&t, 1).starts_with("┌─ > Y0KONAD"));
        assert!(!row_wrapped(&t, 1), "historical prompt row must never soft-wrap");
        assert!(
            grid_line(&t, 2).starts_with("└─ > ls"),
            "row 2 must stay the command row, got: {:?}",
            grid_line(&t, 2).trim_end()
        );
        assert_eq!(t.cursor.row, cursor_row_before, "no vertical drift across animated resize");

        // Now simulate the single settled ble.sh SIGWINCH redraw at 80 cols!
        let top_80 = format!(
            "┌─ > Y0KONAD  DIR ~  {}  Wed 23 Dec  21:34 ─┐",
            "─".repeat(35)
        );
        t.process_bytes(b"\x1b]133;D;0\x07\x1b[2A\r\r\x1b[J\x1b]133;A\x07\r\r\n");
        t.process_bytes(top_80.as_bytes());
        t.process_bytes(b"\r\r\n\xe2\x94\x94\xe2\x94\x80 > \x1b]133;B\x07");

        // Zero ghost prompt rows and zero extra blank lines above the redrawn prompt!
        assert_eq!(t.cursor.row, cursor_row_before);
        let active_headers = (4..t.rows)
            .filter(|&r| grid_line(&t, r).starts_with("┌─ > Y0KONAD"))
            .count();
        assert_eq!(active_headers, 1, "exactly one active prompt header, zero ghosts");
    }

    #[test]
    fn narrow_keeps_right_margined_prompt_box_whole_even_without_osc133() {
        // Even without OSC 133 marks, a width-filling prompt box on a normal-width
        // terminal that stops 2-3 columns short of the right edge (e.g. Starship's
        // right margin or trimmed trailing space) truncates instead of splitting.
        let mut t = make_term(80, 6);
        let box_row = format!("+- > USER {} 19:08 +", "-".repeat(59));
        assert_eq!(box_row.len(), 77); // old_cols - 3
        t.process_bytes(box_row.as_bytes());
        t.process_bytes(b"\r\n+- > ");

        t.resize(50, 6);
        assert_eq!(t.cursor.row, 1, "cursor stays on row 1 without splitting row 0");
        assert!(!row_wrapped(&t, 0));
    }

    #[test]
    fn narrow_truncates_a_width_locked_status_row_instead_of_wrapping_it() {
        // A hard row that filled the old width exactly (a status bar) is cut at the new
        // right edge and keeps one row, so nothing jumps to the left margin as a stray
        // fragment.
        let mut t = make_term(20, 5);
        t.process_bytes(b"cpu i5-7Y54 ready>x9\r\n> ");
        t.resize(10, 5);
        assert_eq!(grid_line(&t, 0).trim_end(), "cpu i5-7Y5");
        assert_eq!(grid_line(&t, 1).trim_end(), ">");
        assert!(!row_wrapped(&t, 0));
    }

    #[test]
    fn narrow_truncates_an_indented_hard_row_instead_of_wrapping_its_tail() {
        // A columnar line placed with leading blanks (a dashboard at a padding column)
        // longer than the new width is cut at the right edge; its tail must not jump to
        // the left margin as a stray fragment.
        let mut t = make_term(20, 5);
        t.process_bytes(b"\x1b[10Ccpu 123\r\n> ");
        t.resize(14, 5);
        assert_eq!(grid_line(&t, 0).trim_end(), "          cpu");
        assert_eq!(grid_line(&t, 1).trim_end(), ">");
        assert!(!row_wrapped(&t, 0));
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
    fn narrowing_with_the_cursor_above_the_tail_keeps_every_row() {
        // Eight 5-cell lines on a 4-row screen: the first five have already scrolled off
        // and the cursor is moved to the top visible row, so the reflow window would start
        // on the cursor and leave the rows below it past the grid's end.
        let mut t = make_term(8, 4);
        for i in 1..=8 {
            t.process_bytes(format!("row{i}0\r\n").as_bytes());
        }
        assert_eq!(t.scrollback.len(), 5, "the head of the output scrolled off");
        t.process_bytes(b"\x1b[1;1H");

        // Each 5-cell line now takes two rows, so the document doubles in height.
        t.resize(4, 4);

        let mut document: Vec<String> = t
            .scrollback
            .iter()
            .map(|cells| cells.iter().map(|cell| cell.c()).collect())
            .collect();
        document.extend((0..4).map(|row| grid_line(&t, row)));
        for i in 1..=8 {
            let marker = format!("row{i}");
            assert!(
                document.iter().any(|line| line.contains(&marker)),
                "row {marker} was dropped; grid+scrollback = {document:?}"
            );
        }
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
        assert_eq!(t.grid[0].cells[3].c(), ' ', "no orphaned lead left behind");
        assert!(!t.grid[0].cells[3].flags().contains(CellFlags::WIDE_CHAR));
        assert_eq!(t.grid[1].cells[0].c(), '中');
        assert!(t.grid[1].cells[0].flags().contains(CellFlags::WIDE_CHAR));
        assert!(t.grid[1].cells[1].flags().contains(CellFlags::WIDE_SPACER));

        // A pair that exactly fills the last two new columns stays where it is.
        let mut u = make_term(6, 2);
        u.process_bytes("AB中".as_bytes());
        u.resize(4, 2);
        assert_eq!(u.grid[0].cells[2].c(), '中');
        assert!(u.grid[0].cells[2].flags().contains(CellFlags::WIDE_CHAR));
        assert!(u.grid[0].cells[3].flags().contains(CellFlags::WIDE_SPACER));

        // Every produced row still obeys the S3 right-edge rule.
        for row in 0..t.rows {
            let cells = &t.grid[row].cells;
            let last = cells.len() - 1;
            assert!(
                !cells[last].flags().contains(CellFlags::WIDE_CHAR),
                "row {row} ends with an orphaned wide lead"
            );
            if cells[last].flags().contains(CellFlags::WIDE_SPACER) {
                assert!(cells[last - 1].flags().contains(CellFlags::WIDE_CHAR));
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
                .map(|row| row.cells.iter().take(10).map(|c| c.c()).collect::<String>())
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
        assert!(t.grid[0].cells[1].flags().contains(CellFlags::WIDE_CHAR));
        assert!(t.grid[0].cells[2].flags().contains(CellFlags::WIDE_SPACER));

        // New width 2 would split the wide pair, so reflow (S8) keeps it whole on the
        // next row and this row ends blank.
        t.resize(2, 2);
        assert_eq!(t.grid[0].cells.len(), 2);
        assert_eq!(grid_line(&t, 0), "A ");
        assert_eq!(t.grid[0].cells[1].c(), ' ');
        assert!(!t.grid[0].cells[1].flags().contains(CellFlags::WIDE_CHAR));
        assert!(!t.grid[0].cells[1].flags().contains(CellFlags::WIDE_SPACER));
        // The row is a soft-wrapped continuation, so its last cell carries the S8 wrap
        // marker rather than being a pristine default cell.
        assert!(row_wrapped(&t, 0));
        assert_eq!(t.grid[1].cells[0].c(), '中');
        assert!(t.grid[1].cells[0].flags().contains(CellFlags::WIDE_CHAR));
        assert!(t.grid[1].cells[1].flags().contains(CellFlags::WIDE_SPACER));
    }

    #[test]
    fn resize_blanks_wide_spacer_without_its_lead() {
        let mut t = make_term(4, 1);
        t.grid[0].cells[2] = spacer_cell();
        t.resize(3, 1);
        assert_eq!(t.grid[0].cells.len(), 3);
        assert_eq!(t.grid[0].cells[2], Cell::default());
        assert!(!t.grid[0].cells[2].flags().contains(CellFlags::WIDE_SPACER));
    }

    #[test]
    fn resize_keeps_wide_char_that_still_fits() {
        let mut t = make_term(6, 1);
        t.process_bytes("中A".as_bytes());
        t.resize(4, 1);
        assert_eq!(t.grid[0].cells.len(), 4);
        assert!(t.grid[0].cells[0].flags().contains(CellFlags::WIDE_CHAR));
        assert!(t.grid[0].cells[1].flags().contains(CellFlags::WIDE_SPACER));
        assert_eq!(t.grid[0].cells[2].c(), 'A');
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
        assert_eq!(t.grid[1].cells[3].c(), 'X');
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
    fn growing_terminal_expands_default_scroll_region_and_preserves_scrollback() {
        // Simulates startup: Terminal::new(80, 24) resized to 50 rows by the compositor.
        let mut t = make_term(20, 24);
        assert_eq!((t.scroll_top, t.scroll_bottom), (0, 23));

        t.resize(20, 50);
        assert_eq!(
            (t.scroll_top, t.scroll_bottom),
            (0, 49),
            "default full-screen scroll region must grow with the window"
        );

        // Emit 70 lines: rows 0..49 must fill downward and 20+ lines must enter scrollback.
        for i in 0..70 {
            t.process_bytes(format!("line-{i}\r\n").as_bytes());
        }
        assert_eq!(t.cursor.row, 49, "cursor must reach the bottom of the grown window");
        assert!(
            t.scrollback.len() >= 20,
            "overflowing lines must be saved in scrollback (got {})",
            t.scrollback.len()
        );
        t.scroll_display(10);
        assert_eq!(t.display_offset, 10, "scrolling up into scrollback must move the viewport");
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

    // --- S2: the pixel-size reports pi-tui asks for before emitting inline images ---

    #[test]
    fn csi_16_t_reports_the_cell_size_in_pixels() {
        let mut t = make_term(10, 5);
        t.set_pixel_metrics(9, 18, 90, 90);
        t.process_bytes(b"\x1b[16t");
        assert_eq!(
            String::from_utf8(t.take_pty_responses()).unwrap(),
            "\x1b[6;18;9t",
            "CSI 16 t answers CSI 6 ; cell height ; cell width t"
        );
    }

    #[test]
    fn csi_16_t_is_silent_when_the_cell_metrics_are_unknown() {
        let mut t = make_term(10, 5);
        t.process_bytes(b"\x1b[16t");
        assert!(
            t.take_pty_responses().is_empty(),
            "an unknown cell size must go unanswered, never reported as 0x0"
        );
    }

    #[test]
    fn csi_14_t_reports_the_text_area_in_pixels() {
        let mut t = make_term(100, 60);
        t.set_pixel_metrics(9, 18, 900, 1080);
        t.process_bytes(b"\x1b[14t");
        assert_eq!(
            String::from_utf8(t.take_pty_responses()).unwrap(),
            "\x1b[4;1080;900t",
            "CSI 14 t answers CSI 4 ; height ; width t"
        );

        // Other `CSI t` variants stay unanswered: phantty reports sizes, it does not
        // implement window resizing from the application.
        t.process_bytes(b"\x1b[18t");
        assert!(t.take_pty_responses().is_empty(), "CSI 18 t is not implemented");
    }

    #[test]
    fn csi_14_t_is_silent_when_the_viewport_is_unknown() {
        let mut t = make_term(10, 5);
        t.process_bytes(b"\x1b[14t");
        assert!(
            t.take_pty_responses().is_empty(),
            "an unknown text area must go unanswered, never reported as 0x0"
        );
    }

    // --- S3: iTerm2 inline images (`OSC 1337 ; File = <args> : <base64>`) ---

    /// Build the exact escape sequence pi-tui emits for an inline image.
    fn osc_file_sequence(args: &str, payload: &[u8]) -> Vec<u8> {
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::STANDARD.encode(payload);
        format!("\x1b]1337;File={}:{}\x07", args, b64).into_bytes()
    }

    #[test]
    fn osc_1337_file_parses_name_and_preserve_aspect_ratio() {
        use base64::Engine as _;
        let name_b64 = base64::engine::general_purpose::STANDARD.encode("picture.png");
        let mut t = make_term(20, 6);
        t.set_pixel_metrics(8, 16, 160, 96);
        t.process_bytes(&osc_file_sequence(
            &format!(
                "inline=1;preserveAspectRatio=0;width=2;height=2;name={}",
                name_b64
            ),
            &red_green_png(),
        ));

        let images = t.images();
        assert_eq!(images.len(), 1);
        assert_eq!(
            images[0].name.as_deref(),
            Some("picture.png"),
            "name= is base64-encoded and must be decoded, not ignored"
        );
        assert_eq!(
            (
                images[0].pixels.placement.target_width,
                images[0].pixels.placement.target_height
            ),
            (16, 32),
            "preserveAspectRatio=0 fills the explicit 2x2 cell box (16x32px)"
        );

        // Both arguments default the way iTerm2 does: no name, aspect ratio preserved.
        let mut d = make_term(20, 6);
        d.set_pixel_metrics(8, 16, 160, 96);
        d.process_bytes(&osc_file_sequence("inline=1;width=2;height=2", &red_green_png()));
        let images = d.images();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].name, None, "no name= means no name");
        assert_eq!(
            (
                images[0].pixels.placement.target_width,
                images[0].pixels.placement.target_height
            ),
            (16, 8),
            "by default the 2x1 image is fitted into the box, not stretched"
        );
        assert_eq!(
            images[0].pixels.placement.offset_y, 12,
            "the leftover rows of the box are split above and below"
        );
    }

    #[test]
    fn an_undecodable_payload_does_not_store_an_image() {
        let mut t = make_term(20, 6);
        t.set_pixel_metrics(8, 16, 160, 96);
        t.process_bytes(&osc_file_sequence("inline=1", b"GIF89a-not-a-png"));
        assert!(
            t.images().is_empty(),
            "only PNG is decoded, so a guessed format never reaches the renderer"
        );
    }

    // --- S3/S4: a malformed or undecodable sequence must change nothing at all ---

    #[test]
    fn malformed_osc_1337_sequences_store_nothing_and_leave_the_terminal_untouched() {
        let mut t = make_term(10, 3);
        t.set_pixel_metrics(8, 16, 80, 48);
        t.process_bytes(b"abc");
        let grid_before: Vec<String> = (0..3).map(|row| grid_line(&t, row)).collect();
        let cursor_before = (t.cursor.row, t.cursor.col, t.cursor.pending_wrap);
        let png = red_green_png();

        let cases: Vec<Vec<u8>> = vec![
            // bad base64 body
            b"\x1b]1337;File=inline=1:not-base64!!\x07".to_vec(),
            // no ':' separating args from the body
            b"\x1b]1337;File=inline=1;size=3\x07".to_vec(),
            // a known command prefix but not `File=`
            b"\x1b]1337;SetMark\x07".to_vec(),
            b"\x1b]1337;CurrentDir=/tmp\x07".to_vec(),
            // `File=` with an empty body
            b"\x1b]1337;File=inline=1:\x07".to_vec(),
            // an empty `File=` body terminated by ST instead of BEL
            b"\x1b]1337;File=inline=1:\x1b\\".to_vec(),
            // a payload that is not a PNG at all
            osc_file_sequence("inline=1;width=3", b"GIF89a-not-a-png"),
            // a real PNG cut in half
            osc_file_sequence("inline=1;width=3", &png[..png.len() / 2]),
        ];

        for seq in &cases {
            t.process_bytes(seq);
            assert!(
                t.images().is_empty(),
                "{:?} must not store an image",
                String::from_utf8_lossy(seq)
            );
            let grid_now: Vec<String> = (0..3).map(|row| grid_line(&t, row)).collect();
            assert_eq!(grid_now, grid_before, "the grid must not change");
            assert_eq!(
                (t.cursor.row, t.cursor.col, t.cursor.pending_wrap),
                cursor_before,
                "the cursor must not move"
            );
        }

        // An unknown key inside a valid sequence is ignored, not fatal (S3).
        t.process_bytes(&osc_file_sequence("inline=1;bogus=7;width=3", &png));
        assert_eq!(
            t.images().len(),
            1,
            "an unknown key must not drop a valid image"
        );
        assert_eq!(t.images()[0].pixels.placement.cols, 3);
    }

    #[test]
    fn an_oversized_inline_image_is_rejected_without_touching_the_terminal() {
        use base64::Engine as _;
        let mut t = make_term(10, 3);
        t.set_pixel_metrics(8, 16, 80, 48);
        t.process_bytes(b"ok");
        let cursor_before = (t.cursor.row, t.cursor.col);

        // A body that decodes past the documented limit, even though `size=` understates it.
        let b64_len = MAX_INLINE_IMAGE_BYTES / 3 * 4 + 8;
        let oversized = format!(
            "\x1b]1337;File=inline=1;size=1:{}\x07",
            "A".repeat(b64_len)
        );
        t.process_bytes(oversized.as_bytes());
        assert!(t.images().is_empty(), "an oversized body is dropped");

        // A declared size past the limit is rejected too, without decoding anything.
        let declared = format!(
            "\x1b]1337;File=inline=1;size={}:{}\x07",
            MAX_INLINE_IMAGE_BYTES + 1,
            base64::engine::general_purpose::STANDARD.encode(red_green_png())
        );
        t.process_bytes(declared.as_bytes());
        assert!(
            t.images().is_empty(),
            "a declared size past the limit is dropped"
        );

        assert_eq!(grid_line(&t, 0).trim_end(), "ok", "the grid is untouched");
        assert_eq!((t.cursor.row, t.cursor.col), cursor_before, "the cursor did not move");
    }

    // --- S3: an accepted image sequence leaves no other state behind ---

    #[test]
    fn printing_and_reports_still_work_after_an_image_sequence() {
        let mut t = make_term(20, 4);
        t.set_pixel_metrics(8, 16, 160, 64);
        // A single-row image: the cursor advance is zero rows, so the assertions below are
        // only about the parser leaving no other state behind.
        t.process_bytes(&osc_file_sequence(
            "inline=1;width=2;height=auto",
            &red_green_png(),
        ));
        assert_eq!(t.images().len(), 1);
        assert_eq!(
            (t.cursor.row, t.cursor.col),
            (0, 0),
            "a one-row image leaves the cursor at its anchor"
        );

        // Text, a DSR reply and the cell-size report all still work right after.
        t.process_bytes(b"hi\x1b[6n\x1b[16t");
        assert_eq!(grid_line(&t, 0).trim_end(), "hi");
        assert_eq!(t.cursor.col, 2);
        assert_eq!(
            String::from_utf8(t.take_pty_responses()).unwrap(),
            "\x1b[1;3R\x1b[6;16;8t",
            "the image sequence must not leak into later replies"
        );
    }

    // --- PRESERVE: the CSI reports sharing the dispatch with the new `CSI t` arm ---

    #[test]
    fn device_status_and_attribute_reports_are_unchanged() {
        let mut t = make_term(10, 4);
        t.process_bytes(b"\x1b[5n\x1b[6n\x1b[c\x1b[>c");
        assert_eq!(
            String::from_utf8(t.take_pty_responses()).unwrap(),
            "\x1b[0n\x1b[1;1R\x1b[?62;22c\x1b[>1;10;0c",
            "DSR, DA1 and DA2 keep their exact replies"
        );
    }

    // --- S5: the cursor rule, decided from what pi actually emits ---

    #[test]
    fn an_image_leaves_the_cursor_on_its_last_row() {
        let mut t = make_term(10, 6);
        t.set_pixel_metrics(8, 8, 80, 48);
        t.process_bytes(&osc_file_sequence(
            "inline=1;width=2;height=auto",
            &square_png(),
        ));
        assert_eq!(
            t.images()[0].pixels.placement.rows,
            2,
            "a 16x16px image in 8x8 cells is two rows tall"
        );
        assert_eq!(
            t.cursor.row, 1,
            "iTerm2 leaves the cursor on the image's last row, not below it"
        );
        assert_eq!(t.cursor.col, 0, "the column is untouched");
    }

    #[test]
    fn a_non_inline_image_is_stored_but_does_not_move_the_cursor() {
        // `inline=0` asks iTerm2 to save the file instead of displaying it, so it must not
        // take up screen rows. phantty only stores it (the renderer skips `inline == false`).
        let mut t = make_term(10, 6);
        t.set_pixel_metrics(8, 8, 80, 48);
        t.process_bytes(&osc_file_sequence(
            "inline=0;width=2;height=auto",
            &square_png(),
        ));
        assert_eq!(t.images().len(), 1, "the payload is still accepted and stored");
        assert!(!t.images()[0].inline);
        assert_eq!(
            (t.cursor.row, t.cursor.col),
            (0, 0),
            "a non-inline image must not advance the cursor"
        );
    }

    #[test]
    fn the_frame_pi_writes_after_an_image_lands_below_it() {
        // pi reserves the image's rows with empty lines, writes the sequence on the last of
        // them after moving up rows-1 (`pi-tui/dist/components/image.js`), and then keeps
        // writing the frame -- the next "\r\n" is in the same write. phantty must therefore
        // advance the cursor before parsing those bytes, or the next line lands on the image.
        let mut t = make_term(10, 6);
        t.set_pixel_metrics(8, 8, 80, 48);
        let mut chunk = osc_file_sequence("inline=1;width=2;height=auto", &square_png());
        chunk.extend_from_slice(b"\r\nAFTER");
        t.process_bytes(&chunk);

        assert_eq!(
            grid_line(&t, 2).trim_end(),
            "AFTER",
            "the line pi writes after the image belongs below it"
        );
        assert_eq!(
            grid_line(&t, 1).trim_end(),
            "",
            "the image rows must stay free of text"
        );
    }

    // --- S4: the memory ceiling of the image store ---

    #[test]
    fn the_image_store_evicts_the_oldest_image_at_its_memory_cap() {
        use base64::Engine as _;
        let name = |n: &str| base64::engine::general_purpose::STANDARD.encode(n);
        let mut t = make_term(20, 6);
        t.set_pixel_metrics(8, 16, 160, 96);
        let png = red_green_png();

        t.process_bytes(&osc_file_sequence(
            &format!("inline=1;width=2;name={}", name("1")),
            &png,
        ));
        assert_eq!(t.images().len(), 1);
        let unit = t.image_memory_bytes;
        assert!(unit > 0, "a stored image has a non-zero cost");
        t.set_image_memory_limit(unit * 2);

        t.process_bytes(&osc_file_sequence(
            &format!("inline=1;width=2;name={}", name("2")),
            &png,
        ));
        t.process_bytes(&osc_file_sequence(
            &format!("inline=1;width=2;name={}", name("3")),
            &png,
        ));

        let names: Vec<String> = t
            .images()
            .iter()
            .map(|image| image.name.clone().unwrap_or_default())
            .collect();
        assert_eq!(
            names,
            vec!["2".to_string(), "3".to_string()],
            "the oldest image is evicted first"
        );
        assert!(
            t.image_memory_bytes <= t.image_memory_limit,
            "the store never stays above its ceiling"
        );

        // Lowering the ceiling evicts what no longer fits, and an image bigger than the whole
        // ceiling is rejected instead of flushing the store.
        t.set_image_memory_limit(unit / 2);
        assert!(t.images().is_empty(), "the store shrinks to fit a lower ceiling");
        t.process_bytes(&osc_file_sequence(
            &format!("inline=1;width=2;name={}", name("4")),
            &png,
        ));
        assert!(
            t.images().is_empty(),
            "an image that cannot fit at all is dropped"
        );
    }

    #[test]
    fn a_full_reset_clears_the_image_store() {
        let mut t = make_term(10, 6);
        t.set_pixel_metrics(8, 8, 80, 48);
        t.process_bytes(&osc_file_sequence("inline=1;width=2", &red_green_png()));
        assert_eq!(t.images().len(), 1);

        t.process_bytes(b"\x1bc"); // RIS: full reset
        assert!(
            t.images().is_empty(),
            "RIS blanks the screen, so the images drawn on it must go too"
        );
        assert_eq!(t.image_memory_bytes, 0, "the memory accounting is released");
    }

    #[test]
    fn a_full_reset_drops_an_image_queued_in_the_same_chunk() {
        let mut t = make_term(10, 6);
        t.set_pixel_metrics(8, 8, 80, 48);
        // CAN ends the OSC (vte dispatches it) without splitting the chunk, so the image
        // is still queued when the RIS that follows resets the screen; it used to be
        // stored right after the reset.
        let mut chunk = osc_file_sequence("inline=1;width=2", &red_green_png());
        chunk.pop(); // the BEL the helper appends
        chunk.push(0x18); // CAN
        chunk.extend_from_slice(b"\x1bc"); // RIS
        t.process_bytes(&chunk);
        assert!(
            t.images().is_empty(),
            "an image queued before the reset must not be stored after it"
        );
        assert_eq!(t.image_memory_bytes, 0, "the memory accounting stays released");
    }

    // --- S5: the anchor is an absolute line, so scrolling moves the image with its content ---

    #[test]
    fn an_image_stays_attached_to_its_line_through_scrolling() {
        let mut t = make_term(20, 4);
        t.set_pixel_metrics(8, 16, 160, 64);
        t.process_bytes(b"a\r\nb\r\n");
        t.process_bytes(&osc_file_sequence("inline=1;width=2", &red_green_png()));
        let anchor = t.images()[0].line;
        assert_eq!(anchor, 2, "the anchor is the absolute line of the cursor");
        assert_eq!(
            t.image_view_top(anchor, 1),
            Some(2),
            "the image is visible two rows into the viewport"
        );

        // Push the image's line into the scrollback.
        for line in 0..8 {
            t.process_bytes(format!("x{}\r\n", line).as_bytes());
        }
        assert!(!t.scrollback.is_empty(), "the content above scrolled back");
        assert_eq!(
            t.images()[0].line,
            anchor,
            "scrolling must not renumber the anchor: it belongs to its line"
        );
        assert_eq!(
            t.image_view_top(anchor, 1),
            None,
            "an image whose line scrolled out of the viewport is not drawn"
        );

        // Scrolling the display back to that line makes it visible again.
        let offset = t.scrollback.len() - anchor;
        t.scroll_display(offset as isize);
        assert_eq!(
            t.image_view_top(anchor, 1),
            Some(0),
            "scrolling back shows the image on the top row again"
        );
    }

    #[test]
    fn an_image_anchor_follows_its_line_across_a_column_reflow() {
        let mut t = make_term(20, 6);
        t.set_pixel_metrics(8, 16, 160, 96);
        t.process_bytes(b"abcdef\r\nghijkl\r\n");
        t.process_bytes(&osc_file_sequence("inline=1;width=2", &red_green_png()));
        assert_eq!(t.images()[0].line, 2, "anchored on the third line");

        // Each hard line above now takes two rows, so the anchor moves from absolute
        // line 2 to line 4 -- still on the same (empty) line, under the same cursor.
        t.resize(3, 6);
        assert_eq!(t.images()[0].line, 4);
        assert_eq!(t.images()[0].line, t.absolute_line(t.cursor.row));
        assert!(t.images()[0].line < t.scrollback.len() + t.rows);
    }

    #[test]
    fn a_new_image_anchors_below_the_existing_scrollback() {
        let mut t = make_term(20, 3);
        t.set_pixel_metrics(8, 16, 160, 48);
        for line in 0..6 {
            t.process_bytes(format!("x{}\r\n", line).as_bytes());
        }
        assert!(!t.scrollback.is_empty());
        let scrolled = t.scrollback.len();
        let row = t.cursor.row;
        t.process_bytes(&osc_file_sequence("inline=1;width=2", &red_green_png()));
        assert_eq!(
            t.images()[0].line,
            scrolled + row,
            "a new anchor counts the lines already in the scrollback"
        );
    }

    // --- ADVISORY: decode-time and store-time budgets ---

    /// CRC-32 (IEEE) so a hand-made PNG chunk passes the decoder's checks.
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &byte in bytes {
            crc ^= byte as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    fn png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let mut body = kind.to_vec();
        body.extend_from_slice(data);
        out.extend_from_slice(&body);
        out.extend_from_slice(&crc32(&body).to_be_bytes());
    }

    /// A PNG whose header claims `width`x`height` and whose pixel data is junk: the shape of the
    /// hostile file the budget exists for. `read_info` accepts it, so only the header-dimension
    /// check can stop it before the decoder allocates `width * height * 4` bytes.
    fn hostile_png(width: u32, height: u32) -> Vec<u8> {
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA, no interlace
        png_chunk(&mut png, b"IHDR", &ihdr);
        png_chunk(&mut png, b"IDAT", &[0x78, 0x9c, 0x00, 0x00, 0x00, 0x00]);
        png_chunk(&mut png, b"IEND", &[]);
        png
    }

    #[test]
    fn a_payload_past_the_pixel_budget_is_rejected_from_its_header() {
        let png = red_green_png(); // 2x1 = 2 pixels
        assert!(
            decode_png_with_budget(&png, 2).is_some(),
            "an image exactly at the budget decodes"
        );
        assert!(
            decode_png_with_budget(&png, 1).is_none(),
            "an image past the budget is rejected before any pixel work"
        );

        assert!(pixel_budget_allows(3840, 2160, MAX_IMAGE_PIXELS), "a 4K screenshot fits");
        assert!(
            !pixel_budget_allows(4000, 4000, MAX_IMAGE_PIXELS),
            "4000x4000 (16 Mi pixels) is past the budget"
        );
        assert!(
            decode_png(&hostile_png(4000, 4000)).is_none(),
            "a hostile 4000x4000 header is dropped before its 64 MiB buffer is allocated"
        );
    }

    #[test]
    fn the_image_store_counts_the_decoded_name_in_its_memory() {
        use base64::Engine as _;
        let mut t = make_term(20, 6);
        t.set_pixel_metrics(9, 18, 180, 108);
        let long_name = "x".repeat(4096);
        let name64 = base64::engine::general_purpose::STANDARD.encode(&long_name);
        t.process_bytes(&osc_file_sequence(
            &format!("inline=1;width=2;name={}", name64),
            &red_green_png(),
        ));
        let image = &t.images()[0];
        assert_eq!(image.name.as_deref(), Some(long_name.as_str()));
        assert!(
            t.image_memory_bytes >= image.pixels.rgba.len() + long_name.len(),
            "the store must account for the decoded name, not only the pixels"
        );
    }

    // --- ADVISORY: an alt-screen image must not leak onto the primary screen ---

    #[test]
    fn an_alt_screen_image_does_not_leak_onto_the_primary_screen() {
        let mut t = make_term(20, 6);
        t.set_pixel_metrics(9, 18, 180, 108);
        t.process_bytes(b"\x1b[?1049h");
        assert!(t.in_alt_screen, "the sequence switched to the alternate screen");
        t.process_bytes(&osc_file_sequence("inline=1;width=2", &red_green_png()));
        assert_eq!(t.images().len(), 1);
        assert!(
            t.images()[0].draws_on_current_screen(true),
            "the image belongs to the screen it was emitted on"
        );

        t.process_bytes(b"\x1b[?1049l");
        assert!(!t.in_alt_screen, "back on the primary screen");
        assert!(
            !t.images()[0].draws_on_current_screen(t.in_alt_screen),
            "the alt-screen image must not be drawn over the shell's rows"
        );

        // The mirror case: a primary-screen image never draws on the alternate screen.
        let mut p = make_term(20, 6);
        p.set_pixel_metrics(9, 18, 180, 108);
        p.process_bytes(&osc_file_sequence("inline=1;width=2", &red_green_png()));
        assert!(p.images()[0].draws_on_current_screen(false));
        assert!(!p.images()[0].draws_on_current_screen(true));
    }

    // --- BLOCKER: an explicit span must be bounded by the grid it lands in ---

    #[test]
    fn an_absurdly_wide_span_is_rejected_without_overflowing() {
        let mut t = make_term(20, 6);
        t.set_pixel_metrics(9, 18, 180, 108);
        t.process_bytes(b"ab");
        let cursor_before = (t.cursor.row, t.cursor.col);

        for span in ["1000000", "1000000000000", "18446744073709551615"] {
            let png = red_green_png();
            let wide = format!("inline=1;width={}", span);
            t.process_bytes(&osc_file_sequence(&wide, &png));
            assert!(
                t.images().is_empty(),
                "width={} must be rejected, not placed",
                span
            );
            let tall = format!("inline=1;height={}", span);
            t.process_bytes(&osc_file_sequence(&tall, &png));
            assert!(
                t.images().is_empty(),
                "height={} must be rejected, not placed",
                span
            );
            assert_eq!(grid_line(&t, 0).trim_end(), "ab", "the grid must not change");
            assert_eq!(
                (t.cursor.row, t.cursor.col),
                cursor_before,
                "the cursor must not move"
            );
        }
    }

    // --- S4: the cell span and pixel box an image is scaled into ---

    fn bounds(cell_width: usize, cell_height: usize, viewport_width: usize, grid_cols: usize, grid_rows: usize) -> ImageBounds {
        ImageBounds {
            cell_width,
            cell_height,
            viewport_width,
            grid_cols,
            grid_rows,
        }
    }

    #[test]
    fn placement_derives_the_rows_from_an_explicit_width() {
        // 200x75 image, 8x16 cell, 10 cells wide: 80px wide, 30px tall, so 2 rows.
        let p = place_image(200, 75, CellSpan::Cells(10), CellSpan::Auto, true, bounds(8, 16, 0, 10, 6))
            .expect("an explicit width is placeable");
        assert_eq!((p.cols, p.rows), (10, 2), "80x30px inside 8x16 cells is 10x2 cells");
        assert_eq!((p.target_width, p.target_height), (80, 30), "no distortion on the derived axis");
        assert_eq!((p.offset_x, p.offset_y), (0, 0));
    }

    #[test]
    fn placement_derives_the_columns_from_an_explicit_height() {
        // 100x50 image, 10x20 cell, 3 rows tall: 60px tall, 120px wide, so 12 columns.
        let p = place_image(100, 50, CellSpan::Auto, CellSpan::Cells(3), true, bounds(10, 20, 0, 12, 3))
            .expect("an explicit height is placeable");
        assert_eq!((p.cols, p.rows), (12, 3), "120x60px inside 10x20 cells is 12x3 cells");
        assert_eq!((p.target_width, p.target_height), (120, 60));
    }

    #[test]
    fn placement_fits_an_auto_span_inside_the_viewport() {
        // Both axes auto: fill the text area's width (400px = 40 cells) and derive the rows.
        let p = place_image(100, 50, CellSpan::Auto, CellSpan::Auto, true, bounds(10, 20, 400, 40, 10))
            .expect("both-auto is placeable when the metrics are known");
        assert_eq!((p.cols, p.rows), (40, 10), "400x200px inside 10x20 cells is 40x10 cells");
        assert_eq!((p.target_width, p.target_height), (400, 200));
    }

    #[test]
    fn placement_with_two_explicit_axes_follows_the_aspect_ratio_flag() {
        // 4x2 cells of 8x16px is a 32x32 box; the 200x75 image does not fit it undistorted.
        let stretched = place_image(200, 75, CellSpan::Cells(4), CellSpan::Cells(2), false, bounds(8, 16, 0, 4, 2))
            .expect("an explicit box is placeable");
        assert_eq!(
            (stretched.target_width, stretched.target_height),
            (32, 32),
            "preserveAspectRatio=0 fills the requested box"
        );
        assert_eq!((stretched.offset_x, stretched.offset_y), (0, 0));

        let fitted = place_image(200, 75, CellSpan::Cells(4), CellSpan::Cells(2), true, bounds(8, 16, 0, 4, 2))
            .expect("an explicit box is placeable");
        assert_eq!(
            (fitted.target_width, fitted.target_height),
            (32, 12),
            "the default fits the box undistorted"
        );
        assert_eq!(
            (fitted.offset_x, fitted.offset_y),
            (0, 10),
            "the leftover cell rows are split above and below"
        );

        // `width=0` is not a width: iTerm2 clients send it for "auto".
        let zero = place_image(100, 50, CellSpan::Cells(0), CellSpan::Cells(2), true, bounds(8, 16, 0, 8, 2))
            .expect("Cells(0) falls back to auto");
        assert_eq!((zero.cols, zero.rows), (8, 2), "Cells(0) derives the width");
    }

    #[test]
    fn a_pixel_box_past_the_budget_is_rejected() {
        // 200x100 cells of 100x100px would be a 20000x10000 pixel box: 200 Mi pixels.
        let b = bounds(100, 100, 200 * 100, 200, 100);
        assert!(
            place_image(10, 10, CellSpan::Cells(200), CellSpan::Cells(100), false, b).is_none(),
            "a pixel box past MAX_IMAGE_PIXELS is rejected, never handed to the renderer"
        );
        let small = place_image(10, 10, CellSpan::Cells(28), CellSpan::Cells(28), false, b)
            .expect("a box below the budget is placeable");
        assert!(
            small.target_width * small.target_height <= MAX_IMAGE_PIXELS,
            "every accepted placement stays inside the budget"
        );
    }

    #[test]
    fn placement_matches_the_emitted_reservation_on_portrait_images() {
        // pi sizes an inline image to at most min(columns - 2, 60) cells wide and at most
        // ceil(that * cell_width / cell_height) rows tall before it emits
        // `width=<columns>;height=auto` (`pi-tui/dist/components/image.js:96-106`,
        // `dist/terminal-image.js:427-441`). Reproducing that cap is what makes the reserved
        // rows equal to the rows pi already left blank; the four images below are the ones the
        // verifier measured in a 62-column terminal of 9x18 cells.
        let b = bounds(9, 18, 62 * 9, 62, 40);
        for (image_w, image_h, cols, rows) in [
            (1000, 1400, 43, 30),
            (1179, 2556, 28, 30),
            (800, 1200, 40, 30),
            (1080, 2400, 27, 30),
        ] {
            let p = place_image(
                image_w,
                image_h,
                CellSpan::Cells(cols),
                CellSpan::Auto,
                true,
                b,
            )
            .expect("the emitted span is placeable");
            assert_eq!(
                (p.cols, p.rows),
                (cols, rows),
                "{}x{} at width={} must reserve pi's rows, not one row more",
                image_w,
                image_h,
                cols
            );
        }
    }

    #[test]
    fn a_portrait_image_does_not_overflow_the_rows_it_reserved() {
        // The same relation end to end: the drawn box must fit the reserved rows, so the text
        // pi writes after the image cannot end up under it.
        let mut t = make_term(62, 40);
        t.set_pixel_metrics(9, 18, 62 * 9, 40 * 18);
        t.process_bytes(&osc_file_sequence(
            "inline=1;width=43;height=auto",
            &sample_png(png::ColorType::Rgba, 100, 140, &vec![0u8; 100 * 140 * 4]),
        ));
        let image = &t.images()[0];
        let placement = image.pixels.placement;
        assert_eq!(placement.rows, 30, "the reserved rows match pi's");
        assert!(
            placement.target_height <= placement.rows * 18,
            "the pixel box must fit inside the reserved rows"
        );
        assert_eq!(
            t.cursor.row, 29,
            "the cursor lands on the last reserved row"
        );
    }

    #[test]
    fn placement_needs_known_cell_metrics() {
        assert!(
            place_image(10, 10, CellSpan::Cells(2), CellSpan::Auto, true, bounds(0, 16, 0, 4, 4)).is_none(),
            "without a cell width there is no pixel box"
        );
        assert!(
            place_image(10, 10, CellSpan::Cells(2), CellSpan::Auto, true, bounds(8, 0, 0, 4, 4)).is_none(),
            "without a cell height there is no row count"
        );
        assert!(place_image(0, 10, CellSpan::Auto, CellSpan::Auto, true, bounds(8, 16, 80, 10, 5)).is_none());
    }

    // --- S4: PNG decoding ---

    /// Encode a PNG with the same crate the terminal decodes with, so the test data is a real
    /// image rather than hand-rolled bytes.
    fn sample_png(color: png::ColorType, width: u32, height: u32, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, width, height);
            encoder.set_color(color);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("png header");
            writer.write_image_data(data).expect("png data");
        }
        out
    }

    /// Two opaque pixels: red then green, 2x1 RGBA.
    fn red_green_png() -> Vec<u8> {
        sample_png(
            png::ColorType::Rgba,
            2,
            1,
            &[255, 0, 0, 255, 0, 255, 0, 255],
        )
    }

    /// A solid 2x2 RGBA image, two cell rows tall in an 8x8 cell.
    fn square_png() -> Vec<u8> {
        sample_png(
            png::ColorType::Rgba,
            2,
            2,
            &[
                0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255,
            ],
        )
    }

    #[test]
    fn a_png_payload_decodes_to_rgba8_pixels() {
        let png = sample_png(
            png::ColorType::Rgba,
            2,
            1,
            &[255, 0, 0, 255, 0, 0, 255, 128],
        );
        let (width, height, rgba) = decode_png(&png).expect("a valid PNG decodes");
        assert_eq!((width, height), (2, 1), "the header dimensions are reported");
        assert_eq!(
            rgba,
            vec![255, 0, 0, 255, 0, 0, 255, 128],
            "RGBA8 is returned unchanged, alpha included"
        );
    }

    #[test]
    fn a_grayscale_png_is_expanded_to_rgba() {
        let png = sample_png(png::ColorType::Grayscale, 2, 1, &[10, 200]);
        let (_, _, rgba) = decode_png(&png).expect("grayscale is a supported PNG color type");
        assert_eq!(rgba, vec![10, 10, 10, 255, 200, 200, 200, 255]);
    }

    #[test]
    fn junk_and_truncated_payloads_do_not_decode() {
        assert!(decode_png(b"not a png at all").is_none(), "junk has no header");
        assert!(decode_png(b"").is_none(), "an empty payload has nothing to decode");
        let png = red_green_png();
        assert!(
            decode_png(&png[..png.len() / 2]).is_none(),
            "a truncated PNG fails cleanly instead of panicking"
        );
        let mut corrupt = png.clone();
        let middle = corrupt.len() / 2;
        corrupt[middle] ^= 0xFF;
        assert!(
            decode_png(&corrupt).is_none(),
            "corrupt pixel data is rejected, not drawn"
        );
    }

    // --- S3/S4: startup sizing must not move the cursor or fill the scrollback ---

    /// `App::new` builds the grid from the configured window size, `resumed` sizes it
    /// again from the real window and the first `Resized` event resizes it once more --
    /// all before the PTY produced a single byte (main.rs). S4: none of that may
    /// disturb a fresh grid, because the first line a program prints must sit on row 0.
    #[test]
    fn startup_sizing_keeps_a_fresh_terminal_on_row_zero() {
        let mut t = make_term(210, 75);
        assert_eq!((t.cursor.row, t.cursor.col), (0, 0));

        t.resize(186, 65);
        assert_eq!(
            (t.cursor.row, t.cursor.col),
            (0, 0),
            "the first startup resize moved the cursor"
        );
        assert!(
            t.scrollback.is_empty(),
            "the first startup resize filled the scrollback"
        );

        t.resize(186, 66);
        assert_eq!(
            (t.cursor.row, t.cursor.col),
            (0, 0),
            "the second startup resize moved the cursor down"
        );
        assert!(
            t.scrollback.is_empty(),
            "the second startup resize filled the scrollback"
        );

        // The first bytes a program writes therefore land on row 0.
        t.process_bytes(b"MARKER");
        assert_eq!(grid_line(&t, 0).trim_end(), "MARKER");
        assert_eq!((t.cursor.row, t.cursor.col), (0, 6));
    }

    #[test]
    fn startup_sizing_never_moves_the_cursor_or_fills_the_scrollback() {
        // Every shape a startup can take: both axes shrunk, grown then shrunk, a
        // single row difference, one axis at a time, and repeated narrowings.
        let sequences: [&[(usize, usize)]; 6] = [
            &[(186, 65), (186, 66)],
            &[(120, 40), (186, 65)],
            &[(209, 74)],
            &[(209, 75)],
            &[(210, 74)],
            &[(186, 65), (186, 66), (150, 50), (186, 65)],
        ];
        for sequence in sequences {
            let mut t = make_term(210, 75);
            for &(cols, rows) in sequence {
                t.resize(cols, rows);
                assert_eq!(
                    (t.cursor.row, t.cursor.col),
                    (0, 0),
                    "resizing to {cols}x{rows} in {sequence:?} moved the cursor"
                );
                assert!(
                    t.scrollback.is_empty(),
                    "resizing to {cols}x{rows} in {sequence:?} filled the scrollback"
                );
            }
        }
    }

    // S4: the startup guard covers the blank startup screen only -- real output must
    // still be preserved by a shrink and restored by the following grow.
    #[test]
    fn after_output_a_resize_still_pushes_lines_into_scrollback() {
        let mut t = make_term(12, 4);
        // Startup sizing happens on the blank grid: nothing to preserve, nothing to push.
        t.resize(10, 4);
        assert!(t.scrollback.is_empty(), "the blank startup grid pushed lines");

        t.process_bytes(b"one\r\ntwo\r\nthree\r\nfour");
        assert_eq!((t.cursor.row, t.cursor.col), (3, 4));

        // The same vertical shrink, now with real output on screen, still pushes.
        t.resize(10, 2);
        assert_eq!(t.scrollback.len(), 2, "a shrink after output pushes lines");
        assert_eq!(scrollback_line(&t, 0).trim_end(), "one");
        assert_eq!(scrollback_line(&t, 1).trim_end(), "two");
        assert_eq!(grid_line(&t, 0).trim_end(), "three");
        assert_eq!(grid_line(&t, 1).trim_end(), "four");
        assert_eq!((t.cursor.row, t.cursor.col), (1, 4));

        // ...and the grow pulls them back, round-tripping the text and the cursor.
        t.resize(10, 4);
        assert!(t.scrollback.is_empty(), "grow pulls the pushed lines back on screen");
        assert_eq!(grid_line(&t, 0).trim_end(), "one");
        assert_eq!(grid_line(&t, 1).trim_end(), "two");
        assert_eq!(grid_line(&t, 2).trim_end(), "three");
        assert_eq!(grid_line(&t, 3).trim_end(), "four");
        assert_eq!((t.cursor.row, t.cursor.col), (3, 4));
    }

    // --- S4/S5: an accepted sequence becomes a placed, anchored image ---

    #[test]
    fn an_osc_1337_file_sequence_stores_a_placed_image() {
        let mut t = make_term(20, 8);
        t.set_pixel_metrics(8, 16, 160, 128);
        t.process_bytes(b"\x1b[3;5H");

        let png = red_green_png();
        let args = format!("inline=1;size={};width=3;height=auto", png.len());
        t.process_bytes(&osc_file_sequence(&args, &png));

        let images = t.images();
        assert_eq!(images.len(), 1, "one sequence stores one image");
        let image = &images[0];
        assert_eq!(
            (image.pixels.width, image.pixels.height),
            (2, 1),
            "the decoded pixel dimensions are kept"
        );
        assert_eq!(
            image.pixels.rgba,
            Arc::new(vec![255, 0, 0, 255, 0, 255, 0, 255]),
            "the stored pixels are the decoded RGBA8 data"
        );
        assert_eq!(
            (
                image.pixels.placement.cols,
                image.pixels.placement.rows,
                image.pixels.placement.target_width,
                image.pixels.placement.target_height
            ),
            (3, 1, 24, 12),
            "width=3 cells of 8x16px, height derived from the aspect ratio"
        );
        assert_eq!(
            (image.line, image.col),
            (2, 4),
            "the image is anchored where the cursor was when the sequence arrived"
        );
        assert!(image.inline, "inline=1 marks the image as drawable");
    }

    #[test]
    fn all_text_includes_scrollback_joins_soft_wraps_and_trims_trailing_blanks() {
        let mut t = make_term(8, 3);
        assert_eq!(t.all_text(), None, "empty terminal returns None");

        // Push two lines into scrollback and leave a soft-wrapped line + trailing blank row on screen.
        t.process_bytes(b"first\r\nsecond\r\n1234567890");
        assert_eq!(
            t.all_text().as_deref(),
            Some("first\nsecond\n1234567890"),
            "all_text must include scrollback and rejoin soft-wrapped rows"
        );
    }

    #[test]
    fn all_text_uses_only_alt_screen_when_active() {
        let mut t = make_term(12, 4);
        t.process_bytes(b"shell-1\r\nshell-2\r\nshell-3\r\nshell-4\r\nshell-5\r\n");
        assert!(!t.scrollback.is_empty());

        // Enter alternate screen (like opencode / vim / pi) and draw two lines.
        t.process_bytes(b"\x1b[?1049hTUI top\r\nTUI body");
        assert_eq!(
            t.all_text().as_deref(),
            Some("TUI top\nTUI body"),
            "alt screen all_text must not leak primary scrollback"
        );
    }

    #[test]
    fn osc_133_tints_command_by_exit_status() {
        let mut t = Terminal::new(20, 4, 100, CursorStyle::Block, Rgb::from_u32(0xFFFFFF), Rgb::from_u32(0));
        t.process_bytes(b"\x1b]133;A\x07$ \x1b]133;B\x07ls\r\n\x1b]133;C\x07\x1b]133;D;0\x07");
        assert_eq!(t.grid[0].cells[2].fg(), Color::Indexed(2));
        assert_eq!(t.grid[0].cells[0].fg(), Color::DefaultFg);
        t.process_bytes(b"\x1b]133;A\x07$ \x1b]133;B\x07zz\r\n\x1b]133;C\x07\x1b]133;D;127\x07");
        assert_eq!(t.grid[1].cells[2].fg(), Color::Indexed(1));
    }

    // --- Dirty-row tracking: the mask must cover everything that can change on screen ---

    fn dirty_setup(cols: usize, rows: usize) -> Terminal {
        let mut t = make_term(cols, rows);
        t.process_bytes(b"alpha\r\nbravo\r\ncharlie\r\ndelta\r\necho\r\nfoxtrot");
        // Consume the initial full repaint and every mark the setup produced.
        let _ = t.take_dirty_rows();
        t
    }

    fn snapshot(t: &Terminal) -> Vec<Vec<Cell>> {
        t.grid.iter().map(|row| row.cells.clone()).collect()
    }

    /// The mask may be a full repaint (`None`); otherwise every row whose cells differ
    /// from the snapshot -- char, foreground, background and flags via `Cell`'s equality --
    /// must be marked dirty.
    fn assert_changed_rows_are_dirty(t: &mut Terminal, before: &[Vec<Cell>], what: &str) {
        let mask: Vec<bool> = match t.take_dirty_rows() {
            None => return,
            Some(mask) => mask.to_vec(),
        };
        assert_eq!(mask.len(), t.rows, "{what}: mask length");
        for (row, old) in before.iter().enumerate() {
            let Some(new) = t.grid.get(row) else { continue };
            if *old != new.cells {
                assert!(
                    mask[row],
                    "{what}: row {row} changed but is not marked dirty"
                );
            }
        }
        for (row, dirty) in mask.iter().enumerate().skip(before.len()) {
            assert!(*dirty, "{what}: new row {row} is not marked dirty");
        }
    }

    #[test]
    fn every_mutation_marks_the_rows_it_changes() {
        type Op = Box<dyn Fn(&mut Terminal)>;
        let cases: Vec<(&str, Op)> = vec![
            ("print one char", Box::new(|t| t.process_bytes(b"X"))),
            (
                "print at last column",
                Box::new(|t| {
                    t.cursor.col = t.cols - 1;
                    t.process_bytes(b"Z");
                }),
            ),
            (
                "wide cjk at last column",
                Box::new(|t| {
                    t.cursor.col = t.cols - 1;
                    t.process_bytes("世".as_bytes());
                }),
            ),
            (
                "newline at bottom row",
                Box::new(|t| {
                    t.cursor.row = t.rows - 1;
                    t.process_bytes(b"\n");
                }),
            ),
            ("erase line", Box::new(|t| t.process_bytes(b"\x1b[2K"))),
            ("erase display", Box::new(|t| t.process_bytes(b"\x1b[2J"))),
            ("insert line", Box::new(|t| t.process_bytes(b"\x1b[2L"))),
            ("delete line", Box::new(|t| t.process_bytes(b"\x1b[2M"))),
            ("cursor left", Box::new(|t| t.process_bytes(b"\x1b[3D"))),
            ("cursor up", Box::new(|t| t.process_bytes(b"\x1b[2A"))),
            ("cursor jump", Box::new(|t| t.process_bytes(b"\x1b[2;5H"))),
            (
                "enter alternate screen",
                Box::new(|t| t.process_bytes(b"\x1b[?1049h")),
            ),
            (
                "leave alternate screen",
                Box::new(|t| {
                    t.process_bytes(b"\x1b[?1049h");
                    let _ = t.take_dirty_rows();
                    t.process_bytes(b"\x1b[?1049l");
                }),
            ),
            (
                "set selection",
                Box::new(|t| {
                    t.selection = Some(Selection {
                        start: GridPoint { line: 0, col: 0 },
                        end: GridPoint { line: 1, col: 3 },
                    })
                }),
            ),
            ("resize", Box::new(|t| t.resize(t.cols + 3, t.rows - 1))),
            ("scroll viewport", Box::new(|t| t.scroll_display(2))),
        ];

        for (what, op) in cases {
            let mut t = dirty_setup(10, 4);
            let before = snapshot(&t);
            op(&mut t);
            assert_changed_rows_are_dirty(&mut t, &before, what);
        }
    }

    #[test]
    fn cursor_movement_dirties_the_row_it_leaves_and_the_row_it_enters() {
        let mut t = make_term(10, 5);
        let _ = t.take_dirty_rows();
        let from = t.cursor.row;
        t.process_bytes(b"\x1b[4;7H");
        let to = t.cursor.row;
        assert_ne!(from, to, "the jump moved the cursor");
        assert!(t.is_dirty(from), "the row the cursor left");
        assert!(t.is_dirty(to), "the row the cursor entered");
        let mask = t
            .take_dirty_rows()
            .expect("a cursor move alone never forces a full repaint");
        assert!(mask[from] && mask[to]);
    }

    #[test]
    fn cursor_visibility_and_shape_changes_dirty_their_row() {
        let mut t = make_term(10, 5);
        let _ = t.take_dirty_rows();
        t.process_bytes(b"\x1b[?25l"); // hide the cursor
        assert!(t.is_dirty(0));
        let _ = t.take_dirty_rows();
        t.process_bytes(b"\x1b[4 q"); // underline cursor shape
        assert!(t.is_dirty(0));
    }

    #[test]
    fn a_change_that_touches_no_cell_does_not_dirty_the_frame() {
        let mut t = make_term(10, 5);
        let _ = t.take_dirty_rows(); // consume the initial full repaint
        t.process_bytes(b"\x1b[1m"); // SGR only changes the template for future cells
        let mask = t
            .take_dirty_rows()
            .expect("a no-op must not force a full repaint");
        assert!(mask.iter().all(|dirty| !dirty), "no row should be dirty: {mask:?}");
    }

    #[test]
    fn mark_all_dirty_marks_every_row_of_the_visible_screen() {
        let mut t = make_term(8, 4);
        let _ = t.take_dirty_rows();
        t.mark_all_dirty();
        for row in 0..t.rows {
            assert!(t.is_dirty(row), "row {row}");
        }
        assert!(
            t.take_dirty_rows().is_none(),
            "a full repaint is reported as None"
        );
    }

}
