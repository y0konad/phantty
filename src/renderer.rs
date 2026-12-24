//! Ultra-fast, zero-GPU-bloat CPU framebuffer renderer for `softbuffer`.
//! Uses integer alpha blending and pre-rasterized glyphs for <1ms frames and minimal RSS.

use crate::config::Config;
use crate::font::{FontAtlas, FontStyle};
#[cfg(test)]
use crate::term::cell::resolve_color;
use crate::term::cell::{CellFlags, Color, Rgb};
use crate::term::{CursorStyle, DecodedImage, GridPoint, ImagePlacement, Terminal, MAX_IMAGE_PIXELS};
use crate::windows::{BarRow, SegmentRole, Tint, SHELL_TINTS};
use unicode_width::UnicodeWidthChar;

/// Fast integer alpha blend of `fg` over `bg` using 8-bit coverage `alpha` (0..=255).
#[cfg(test)]
#[inline(always)]
fn blend(bg: Rgb, fg: Rgb, alpha: u8) -> u32 {
    if alpha == 0 {
        return bg.to_u32();
    }
    if alpha == 255 {
        return fg.to_u32();
    }
    let a = alpha as u32;
    let inv = 255 - a;
    let r = (fg.r as u32 * a + bg.r as u32 * inv + 127) / 255;
    let g = (fg.g as u32 * a + bg.g as u32 * inv + 127) / 255;
    let b = (fg.b as u32 * a + bg.b as u32 * inv + 127) / 255;
    (r << 16) | (g << 8) | b
}

/// Premultiplied ARGB8888 pixel (`0xAARRGGBB`) for Wayland `wl_shm::Format::Argb8888`.
#[inline(always)]
pub fn premul_argb(c: Rgb, alpha: u8) -> u32 {
    if alpha == 255 {
        return 0xFF00_0000 | ((c.r as u32) << 16) | ((c.g as u32) << 8) | (c.b as u32);
    }
    if alpha == 0 {
        return 0;
    }
    let a = alpha as u32;
    let rb = ((c.r as u32) << 16) | (c.b as u32);
    let rb = rb * a + 0x0080_0080;
    let rb = ((rb + ((rb >> 8) & 0x00FF_00FF)) >> 8) & 0x00FF_00FF;
    let g = (c.g as u32) * a + 128;
    let g = (g + (g >> 8)) >> 8;
    (a << 24) | rb | (g << 8)
}

/// Porter-Duff `SRC_OVER` of an opaque RGB foreground with 8-bit coverage `cov` over a
/// premultiplied ARGB8888 destination pixel. Uses SWAR 2-channel parallel arithmetic with
/// zero integer divisions; verified 100% bit-identical to `(x + 127) / 255` for all inputs.
#[inline(always)]
pub fn blend_over_premul(dst: u32, fg: Rgb, cov: u8) -> u32 {
    let fg_opaque = 0xFF00_0000 | ((fg.r as u32) << 16) | ((fg.g as u32) << 8) | (fg.b as u32);
    let fg_rb = ((fg.r as u32) << 16) | (fg.b as u32);
    let fg_ag = 0x00FF_0000 | (fg.g as u32);
    blend_over_premul_prepared(dst, fg_opaque, fg_rb, fg_ag, cov)
}

/// Inner-loop version of [`blend_over_premul`] with the foreground channels pre-packed
/// outside the per-pixel loop.
#[inline(always)]
fn blend_over_premul_prepared(dst: u32, fg_opaque: u32, fg_rb: u32, fg_ag: u32, cov: u8) -> u32 {
    if cov == 0 {
        return dst;
    }
    if cov == 255 {
        return fg_opaque;
    }
    let a_s = cov as u32;
    let inv = 255 - a_s;
    let dst_rb = dst & 0x00FF_00FF;
    let dst_ag = (dst >> 8) & 0x00FF_00FF;

    let rb = fg_rb * a_s + dst_rb * inv + 0x0080_0080;
    let rb = ((rb + ((rb >> 8) & 0x00FF_00FF)) >> 8) & 0x00FF_00FF;

    let ag = fg_ag * a_s + dst_ag * inv + 0x0080_0080;
    let ag = ((ag + ((ag >> 8) & 0x00FF_00FF)) >> 8) & 0x00FF_00FF;

    (ag << 8) | rb
}

#[inline(always)]
fn fill_rect(
    buf: &mut [u32],
    buf_w: usize,
    buf_h: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    color: u32,
) {
    let x_end = (x + w).min(buf_w);
    let y_end = (y + h).min(buf_h);
    if x >= x_end || y >= y_end {
        return;
    }
    for row in y..y_end {
        let start = row * buf_w + x;
        buf[start..start + (x_end - x)].fill(color);
    }
}

/// Nearest-neighbour source pixel index for destination index `dst` of a box `dst_len`
/// samples long mapped onto `src_len` source pixels. Integer arithmetic only, so the scaling
/// of one frame cannot depend on floating-point rounding.
#[inline]
pub fn nearest_source_index(dst: usize, dst_len: usize, src_len: usize) -> usize {
    if dst_len == 0 || src_len == 0 {
        return 0;
    }
    ((dst * src_len) / dst_len).min(src_len - 1)
}

/// Top-left pixel of an image anchored at cell column `col` and viewport row `view_row`,
/// including the window padding and the letterbox offset of its placement. `view_row` is
/// signed because an image may start above the viewport.
#[allow(clippy::too_many_arguments)]
pub fn image_origin(
    col: usize,
    view_row: isize,
    cell_width: usize,
    cell_height: usize,
    pad_x: usize,
    pad_y: usize,
    placement: ImagePlacement,
) -> (isize, isize) {
    (
        pad_x as isize + col as isize * cell_width as isize + placement.offset_x as isize,
        pad_y as isize + view_row * cell_height as isize + placement.offset_y as isize,
    )
}

/// Composite one decoded inline image into the framebuffer at pixel `(x, y)` (S5), using
/// nearest-neighbour scaling, alpha blending over whatever the cell pass already drew, and
/// clipping to both the image box and the `clip` rectangle (`x0, y0, x1, y1`, exclusive end).
///
/// `x`/`y` are signed so an image that starts above or left of the viewport still draws its
/// visible part.
#[cfg(test)]
pub fn draw_image(
    buf: &mut [u32],
    buf_w: usize,
    buf_h: usize,
    x: isize,
    y: isize,
    clip: (usize, usize, usize, usize),
    image: &DecodedImage,
) {
    let placement = image.placement;
    if placement.target_width == 0 || placement.target_height == 0 || image.rgba.len() < 4 {
        return;
    }
    // Defence in depth: never iterate a box past the pixel budget, even if a future producer of
    // `ImagePlacement` hands the renderer one.
    if placement.target_width.saturating_mul(placement.target_height) > MAX_IMAGE_PIXELS {
        return;
    }
    let (src_x, src_y, src_w, src_h) = image.source_rect_clamped();
    if src_w == 0 || src_h == 0 {
        return;
    }
    let (clip_x0, clip_y0, clip_x1, clip_y1) = clip;
    for dy in 0..placement.target_height {
        let dst_y = y + dy as isize;
        if dst_y < clip_y0 as isize || dst_y >= clip_y1 as isize || dst_y >= buf_h as isize {
            continue;
        }
        let sy = src_y + nearest_source_index(dy, placement.target_height, src_h);
        let src_row = sy * image.width * 4;
        let row_offset = dst_y as usize * buf_w;
        for dx in 0..placement.target_width {
            let dst_x = x + dx as isize;
            if dst_x < clip_x0 as isize || dst_x >= clip_x1 as isize || dst_x >= buf_w as isize {
                continue;
            }
            let sx = src_x + nearest_source_index(dx, placement.target_width, src_w);
            let src = src_row + sx * 4;
            let alpha = image.rgba[src + 3];
            if alpha == 0 {
                continue;
            }
            let fg = Rgb::new(image.rgba[src], image.rgba[src + 1], image.rgba[src + 2]);
            let index = row_offset + dst_x as usize;
            let bg = Rgb::from_u32(buf[index]);
            buf[index] = blend(bg, fg, alpha);
        }
    }
}

/// Composite an inline image over a premultiplied ARGB8888 framebuffer so images stay opaque
/// on translucent terminal backgrounds. Pre-clips both axes and precomputes the horizontal
/// source-pixel map once so inner rows perform zero divisions and zero bounds checks.
fn draw_image_premul(
    buf: &mut [u32],
    buf_w: usize,
    buf_h: usize,
    x: isize,
    y: isize,
    clip: (usize, usize, usize, usize),
    image: &DecodedImage,
) {
    let placement = image.placement;
    if placement.target_width == 0 || placement.target_height == 0 || image.rgba.len() < 4 {
        return;
    }
    if placement.target_width.saturating_mul(placement.target_height) > MAX_IMAGE_PIXELS {
        return;
    }
    let (src_x, src_y, src_w, src_h) = image.source_rect_clamped();
    if src_w == 0 || src_h == 0 {
        return;
    }
    let (clip_x0, clip_y0, clip_x1, clip_y1) = clip;
    let cx0 = clip_x0.min(buf_w) as isize;
    let cy0 = clip_y0.min(buf_h) as isize;
    let cx1 = clip_x1.min(buf_w) as isize;
    let cy1 = clip_y1.min(buf_h) as isize;
    if cx0 >= cx1 || cy0 >= cy1 {
        return;
    }

    let dx_start = (cx0 - x).max(0) as usize;
    let dx_end = (cx1 - x).min(placement.target_width as isize).max(0) as usize;
    let dy_start = (cy0 - y).max(0) as usize;
    let dy_end = (cy1 - y).min(placement.target_height as isize).max(0) as usize;
    if dx_start >= dx_end || dy_start >= dy_end {
        return;
    }

    let span_w = dx_end - dx_start;
    let dst_x0 = (x + dx_start as isize) as usize;
    let mut sx_offsets = Vec::with_capacity(span_w);
    for dx in dx_start..dx_end {
        let sx = src_x + nearest_source_index(dx, placement.target_width, src_w);
        sx_offsets.push(sx * 4);
    }

    let rgba = image.rgba.as_slice();
    let img_stride = image.width * 4;
    for dy in dy_start..dy_end {
        let dst_y = (y + dy as isize) as usize;
        let sy = src_y + nearest_source_index(dy, placement.target_height, src_h);
        let src_row = &rgba[sy * img_stride..];
        let dst_row = &mut buf[dst_y * buf_w + dst_x0..dst_y * buf_w + dst_x0 + span_w];
        for (dst_px, &sx_off) in dst_row.iter_mut().zip(&sx_offsets) {
            let alpha = src_row[sx_off + 3];
            if alpha == 0 {
                continue;
            }
            if alpha == 255 {
                *dst_px = 0xFF00_0000
                    | ((src_row[sx_off] as u32) << 16)
                    | ((src_row[sx_off + 1] as u32) << 8)
                    | (src_row[sx_off + 2] as u32);
            } else {
                let fg = Rgb::new(src_row[sx_off], src_row[sx_off + 1], src_row[sx_off + 2]);
                *dst_px = blend_over_premul(*dst_px, fg, alpha);
            }
        }
    }
}

/// Draw a top-right notification badge (black background, crisp white border, white text).
pub fn draw_toast(
    buf: &mut [u32],
    width: usize,
    height: usize,
    fonts: &mut FontAtlas,
    label: &str,
) {
    if width == 0 || height == 0 || label.is_empty() {
        return;
    }
    let cw = fonts.cell_width.max(1);
    let ch = fonts.cell_height.max(1);
    let baseline = fonts.baseline;
    let char_count = label.chars().count();
    let pad_x = 12usize;
    let pad_y = 6usize;
    let margin = 12usize;
    let border = 1usize;

    let box_w = (char_count * cw + pad_x * 2 + border * 2).min(width);
    let box_h = (ch + pad_y * 2 + border * 2).min(height);
    if box_w <= border * 2 || box_h <= border * 2 {
        return;
    }

    let x0 = width.saturating_sub(box_w + margin);
    let y0 = margin.min(height.saturating_sub(box_h));

    let black = premul_argb(Rgb::new(0, 0, 0), 255);
    let white = premul_argb(Rgb::new(255, 255, 255), 255);
    let white_rgb = Rgb::new(255, 255, 255);

    // Opaque pure-black interior
    fill_rect(buf, width, height, x0, y0, box_w, box_h, black);
    // Crisp 1px white border on all 4 edges
    fill_rect(buf, width, height, x0, y0, box_w, border, white);
    fill_rect(
        buf,
        width,
        height,
        x0,
        y0 + box_h.saturating_sub(border),
        box_w,
        border,
        white,
    );
    fill_rect(buf, width, height, x0, y0, border, box_h, white);
    fill_rect(
        buf,
        width,
        height,
        x0 + box_w.saturating_sub(border),
        y0,
        border,
        box_h,
        white,
    );

    // Centered white text
    let text_x = x0 + border + pad_x;
    let text_y = y0 + border + pad_y;
    for (idx, c) in label.chars().enumerate() {
        if c == ' ' {
            continue;
        }
        let glyph = fonts.get_glyph(c, FontStyle::Bold);
        let gm = glyph.metrics;
        if gm.width == 0 || gm.height == 0 {
            continue;
        }
        let px = text_x + idx * cw;
        let gx_start = px as i32 + gm.xmin;
        let gy_start = text_y as i32 + baseline + gm.y_offset;
        for gy in 0..gm.height {
            let dst_y = gy_start + gy as i32;
            if dst_y < (y0 + border) as i32 || dst_y >= (y0 + box_h - border) as i32 {
                continue;
            }
            let row_off = dst_y as usize * width;
            let bmp_off = gy * gm.width;
            for gx in 0..gm.width {
                let cov = glyph.bitmap[bmp_off + gx];
                if cov == 0 {
                    continue;
                }
                let dst_x = gx_start + gx as i32;
                if dst_x < (x0 + border) as i32 || dst_x >= (x0 + box_w - border) as i32 {
                    continue;
                }
                let i = row_off + dst_x as usize;
                buf[i] = blend_over_premul(buf[i], white_rgb, cov);
            }
        }
    }
}

/// Display columns of one character in the bar.
///
/// Every printable ASCII character is one column, so the common case skips the
/// Unicode width tables; control characters keep their zero width and anything
/// else asks `UnicodeWidthChar`.
fn char_columns(c: char) -> usize {
    if c.is_ascii() && !c.is_ascii_control() {
        1
    } else {
        UnicodeWidthChar::width(c).unwrap_or(0)
    }
}

/// Claude's orange and pi's pink are not in the 16 color palette.
const CLAUDE_ORANGE: Rgb = Rgb::new(0xD9, 0x77, 0x57);
const PI_PINK: Rgb = Rgb::new(0xF4, 0x8F, 0xB1);

/// The color of a tab's rail and number. Shell windows rotate through theme
/// colors that cannot be mistaken for an agent's orange, pink or blue.
fn tint_color(tint: Tint, config: &Config) -> Rgb {
    const SHELL_PALETTE: [usize; SHELL_TINTS] = [3, 2, 6, 1];
    match tint {
        Tint::Claude => CLAUDE_ORANGE,
        Tint::Pi => PI_PINK,
        Tint::Agy => config.palette[12],
        Tint::Shell(slot) => config.palette[SHELL_PALETTE[slot % SHELL_TINTS]],
    }
}

/// Draw the tab bar on screen row 0 with phantty's own font (S1).
///
/// Each `BarSegment` owns `width` columns; the active one is highlighted across
/// its whole slot. The text was already truncated to the slot by `Windows`, so
/// this only lays the glyphs out cell by cell (wide chars take two columns).
pub fn draw_bar(
    buf: &mut [u32],
    width: usize,
    height: usize,
    bar: &BarRow,
    fonts: &mut FontAtlas,
    config: &Config,
) {
    if width == 0 || height == 0 || bar.segments.is_empty() {
        return;
    }
    let pad_x = config.window_padding_x as usize;
    let pad_y = config.window_padding_y as usize;
    let cw = fonts.cell_width.max(1);
    let ch = fonts.cell_height.max(1);
    let baseline = fonts.baseline;

    let dim = config.palette[8];
    let active_bg = config.selection_bg;
    let foreground = config.foreground;
    let mut slot_col = 0usize;
    let total_cols = bar.width();
    for segment in &bar.segments {
        let slot_x = pad_x + slot_col * cw;
        let slot_w = segment.width.min(total_cols.saturating_sub(slot_col)) * cw;
        let is_tab = segment.role == SegmentRole::Tab;
        let tint = tint_color(segment.tint, config);
        if is_tab {
            // Every tab carries its color on a 2 px rail; the active one is also lifted.
            if segment.active {
                fill_rect(buf, width, height, slot_x, pad_y, slot_w, ch, premul_argb(active_bg, 255));
            }
            fill_rect(buf, width, height, slot_x, pad_y, 2.min(slot_w), ch, premul_argb(tint, 255));
        }

        let mut col = 0usize;
        for c in segment.text.chars() {
            let cell_span = char_columns(c);
            if cell_span == 0 {
                continue;
            }
            if col + cell_span > segment.width {
                break;
            }
            if c != ' ' {
                let fg = if is_tab && col >= 1 && col < 1 + segment.num_len {
                    tint
                } else if is_tab && segment.active {
                    foreground
                } else {
                    dim
                };
                let glyph = fonts.get_glyph(c, FontStyle::Regular);
                let gm = glyph.metrics;
                if gm.width > 0 && gm.height > 0 {
                    let px = slot_x + col * cw;
                    let gx_start = px as i32 + gm.xmin;
                    let gy_start = pad_y as i32 + baseline + gm.y_offset;
                    for gy in 0..gm.height {
                        let dst_y = gy_start + gy as i32;
                        if dst_y < 0 || dst_y >= height as i32 {
                            continue;
                        }
                        let row_off = dst_y as usize * width;
                        let bmp_off = gy * gm.width;
                        for gx in 0..gm.width {
                            let cov = glyph.bitmap[bmp_off + gx];
                            if cov == 0 {
                                continue;
                            }
                            let dst_x = gx_start + gx as i32;
                            if dst_x < slot_x as i32
                                || dst_x >= (slot_x + slot_w) as i32
                                || dst_x >= width as i32
                            {
                                continue;
                            }
                            let idx = row_off + dst_x as usize;
                            buf[idx] = blend_over_premul(buf[idx], fg, cov);
                        }
                    }
                }
            }
            col += cell_span;
        }
        slot_col += segment.width;
    }
}

/// What a frame needs to know about the presentation besides the terminal state.
pub struct FrameDamage<'a> {
    /// The bar row was rebuilt this frame, so its band must be repainted.
    pub bar_rebuilt: bool,
    /// Bands that changed in the previous frame but may not be in `buf` yet: a
    /// presenter that alternates buffers writes each one every other frame, so
    /// the rows of the frame before last are still missing from this one.
    /// Index 0 is the bar band, `i + 1` is terminal row `i`, and the last index
    /// is the padding below the grid. Updated in place to this frame's changes.
    pub carry: &'a mut [bool],
}

/// Compile-time lookup table for xterm-256 colors `16..=255` (the 6x6x6 cube and
/// 24-step grayscale ramp are theme-independent constants). Avoids rebuilding a
/// 256-entry palette array on every frame.
const XTERM_256_EXT: [Rgb; 240] = {
    let mut table = [Rgb::new(0, 0, 0); 240];
    let mut i = 0usize;
    while i < 240 {
        let idx = i + 16;
        table[i] = if idx < 232 {
            let c = idx - 16;
            let r = (c / 36) as u8;
            let g = ((c % 36) / 6) as u8;
            let b = (c % 6) as u8;
            Rgb::new(
                if r == 0 { 0 } else { 55 + r * 40 },
                if g == 0 { 0 } else { 55 + g * 40 },
                if b == 0 { 0 } else { 55 + b * 40 },
            )
        } else {
            let v = 8 + ((idx - 232) as u8) * 10;
            Rgb::new(v, v, v)
        };
        i += 1;
    }
    table
};

/// `resolve_color` backed by the theme's 16-color palette and compile-time
/// `XTERM_256_EXT`. Byte-identical to `resolve_color` for every `Color` variant.
#[inline(always)]
fn resolve_fast(c: Color, fg: Rgb, bg: Rgb, palette: &[Rgb; 16]) -> Rgb {
    match c {
        Color::DefaultFg => fg,
        Color::DefaultBg => bg,
        Color::Rgb(rgb) => rgb,
        Color::Indexed(i) if i < 16 => palette[i as usize],
        Color::Indexed(i) => XTERM_256_EXT[(i - 16) as usize],
    }
}

/// Stack-backed boolean buffer for up to 256 bands (covers >4K displays) with
/// automatic heap fallback for extreme row counts — zero heap allocs per frame.
enum BandFlags {
    Stack([bool; 256], usize),
    Heap(Vec<bool>),
}

impl BandFlags {
    #[inline]
    fn new(len: usize) -> Self {
        if len <= 256 {
            Self::Stack([false; 256], len)
        } else {
            Self::Heap(vec![false; len])
        }
    }

    #[inline]
    fn as_mut_slice(&mut self) -> &mut [bool] {
        match self {
            Self::Stack(arr, len) => &mut arr[..*len],
            Self::Heap(v) => v,
        }
    }
}

/// Inclusive column range of `line` that the ordered selection covers, or `None`.
/// Mirrors `Terminal::is_selected` (`pt >= start && pt <= end` on `(line, col)`).
#[inline]
fn selected_cols(selection: (GridPoint, GridPoint), line: usize, cols: usize) -> Option<(usize, usize)> {
    let (start, end) = selection;
    if cols == 0 || line < start.line || line > end.line {
        return None;
    }
    let lo = if line == start.line { start.col } else { 0 };
    let hi = if line == end.line { end.col } else { cols - 1 };
    let hi = hi.min(cols - 1);
    if lo > hi {
        None
    } else {
        Some((lo, hi))
    }
}

/// Pixel range of one band: 0 is the bar and top padding, `1..=rows` are the
/// terminal rows, and `rows + 1` is the padding below the grid.
fn band_pixels(
    band: usize,
    rows: usize,
    grid_top: usize,
    ch: usize,
    height: usize,
) -> (usize, usize) {
    let (y0, y1) = if band == 0 {
        (0, grid_top)
    } else if band <= rows {
        (grid_top + (band - 1) * ch, grid_top + band * ch)
    } else {
        (grid_top + rows * ch, height)
    };
    (y0.min(height), y1.min(height))
}

/// Render the terminal viewport into the pixel slice (premultiplied ARGB8888).
///
/// Only the rows the terminal marks dirty are repainted. A dirty band is widened
/// by one row on each side because glyph ink can overflow its cell row, and the
/// cursor row is always repainted. The bar band follows
/// [`FrameDamage::bar_rebuilt`]; the toast is redrawn whenever it is visible (its
/// box is opaque, so that is idempotent). Anything that composites across rows
/// (inline images, the scrollback indicator) falls back to a full repaint.
#[allow(clippy::too_many_arguments)]
pub fn render_terminal(
    buf: &mut [u32],
    width: usize,
    height: usize,
    term: &mut Terminal,
    fonts: &mut FontAtlas,
    config: &Config,
    focused: bool,
    toast: Option<&str>,
    bar: &BarRow,
    damage: FrameDamage<'_>,
) -> Vec<(i32, i32, i32, i32)> {
    if width == 0 || height == 0 || buf.len() < width * height {
        return Vec::new();
    }

    let bg_alpha = (config.background_opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
    let bg_u32 = premul_argb(config.background, bg_alpha);

    let pad_x = config.window_padding_x as usize;
    let pad_y = config.window_padding_y as usize;
    let cw = fonts.cell_width;
    let ch = fonts.cell_height;
    let baseline = fonts.baseline;
    // S1: the bar owns screen row 0, the visible window starts at row 1.
    let grid_top = pad_y + ch;

    let cursor_visible = term.cursor.visible && term.display_offset == 0;
    let cursor_row = term.cursor.row;
    let cursor_col = term.cursor.col;
    let cursor_style = term.cursor.style;

    let rows = term.rows;
    let bands = rows + 2;

    let palette = &config.palette;
    let selection = term.selection.map(|sel| sel.ordered());
    let sb_len = if term.in_alt_screen {
        0
    } else {
        term.scrollback.len()
    };
    let offset = if term.in_alt_screen {
        0
    } else {
        term.display_offset.min(sb_len)
    };
    let line_base = sb_len - offset;

    // Only check whether any inline image is actually *visible* in the current viewport.
    // Off-screen images in scrollback cost zero work, and even on-screen images stay on
    // the partial dirty-row path by clipping compositing to only the painted bands.
    let has_visible_images = term.images().iter().any(|image| {
        image.draws_on_current_screen(term.in_alt_screen)
            && term.image_view_top(image.line, image.rows()).is_some()
    });
    let indicator_geometry = if !term.in_alt_screen
        && term.display_offset > 0
        && !term.scrollback.is_empty()
    {
        let total = term.scrollback.len() + term.rows;
        let thumb_h = ((term.rows as f32 / total as f32) * height as f32).max(20.0) as usize;
        let scroll_ratio = 1.0 - (term.display_offset as f32 / term.scrollback.len() as f32);
        let thumb_y = ((height.saturating_sub(thumb_h)) as f32 * scroll_ratio) as usize;
        Some((thumb_y, thumb_h))
    } else {
        None
    };

    let has_carry = damage.carry.len() >= bands;
    let mut changed_buf = BandFlags::new(bands);
    let changed = changed_buf.as_mut_slice();
    let invalidated = match term.take_dirty_rows() {
        None => {
            changed.fill(true);
            true
        }
        Some(dirty) => {
            changed[0] = damage.bar_rebuilt;
            // While scrolled back the viewport shows anchored scrollback lines, not
            // the live grid: grid-row dirtiness (new output at the bottom) must not
            // repaint the user's current view. User scrolling and eviction clamping
            // still set `full_redraw`, which takes the `None` path above.
            if offset == 0 {
                for (band, &flag) in dirty.iter().enumerate().take(rows) {
                    changed[band + 1] = flag;
                }
            }
            false
        }
    };
    let current_span = indicator_geometry
        .and_then(|(y0, h)| span_bands(y0, y0 + h, rows, grid_top, ch, height));
    // Repaint both the previous indicator position (to erase the old thumb) and
    // the new one, but only those bands instead of the whole screen.
    for span in [term.indicator_span, current_span].into_iter().flatten() {
        let s = span.0.min(bands - 1);
        let e = span.1.min(bands - 1);
        for flag in &mut changed[s..=e] {
            *flag = true;
        }
    }
    let full = invalidated || !has_carry;

    // Bands to repaint: this frame's changes plus what the buffer may still lack
    // from the previous frame, each widened by one band for glyph overflow.
    let mut paint_buf = BandFlags::new(bands);
    let paint = paint_buf.as_mut_slice();
    if full {
        paint.fill(true);
    } else {
        let mut any_dirty = false;
        for band in 0..bands {
            if changed[band] || damage.carry[band] {
                any_dirty = true;
                paint[band] = true;
                if band > 0 {
                    paint[band - 1] = true;
                }
                if band + 1 < bands {
                    paint[band + 1] = true;
                }
            }
        }
        // If nothing changed and this buffer has no carried bands, skip all painting
        // and return empty damage so the presenter skips committing a redundant frame.
        if !any_dirty {
            term.indicator_span = current_span;
            return Vec::new();
        }
        // When painting an active partial frame, always keep the cursor row fresh.
        if cursor_visible && cursor_row < rows {
            let band = cursor_row + 1;
            paint[band] = true;
            if band > 1 {
                paint[band - 1] = true;
            }
            if band + 1 < bands {
                paint[band + 1] = true;
            }
        }
    }

    // Clear every band that will be drawn before drawing any row, so a glyph
    // overflowing from a neighbouring row lands on a clean band instead of
    // blending over the previous frame's ink.
    if full {
        // Always fill background cleanly (a single memset of ~2MB takes ~0.15ms on
        // modern CPUs and guarantees zero artifacts on resize, buffer swaps, or
        // padding areas).
        buf[..width * height].fill(bg_u32);
    } else {
        for (band, &dirty) in paint.iter().enumerate() {
            if !dirty {
                continue;
            }
            let (y0, y1) = band_pixels(band, rows, grid_top, ch, height);
            if y0 < y1 {
                buf[y0 * width..y1 * width].fill(bg_u32);
            }
        }
    }

    // Snapshot row cells count without holding immutable borrow during glyph lookup
    let cols_to_draw = term.cols;

    for row_idx in 0..rows {
        if !paint[row_idx + 1] {
            continue;
        }
        let py = grid_top + row_idx * ch;
        if py >= height {
            break;
        }

        // Hoisted out of both column loops: one slice per row, and the row's
        // selection range computed once instead of one `is_selected` per cell.
        let cells = term.visible_row(row_idx);
        let sel_cols = selection.and_then(|sel| selected_cols(sel, line_base + row_idx, cols_to_draw));
        let row_has_cursor = cursor_visible && row_idx == cursor_row;

        // Pass 1: draw all cell backgrounds first so wide Nerd Font icons (and any
        // glyph overflowing into a trailing space cell) are never sliced by the next
        // cell's background fill. Adjacent equal-color cells are batched into one
        // `fill_rect`, and plain default-bg cells skip color resolution completely.
        let pass1_limit = if sel_cols.is_some() || row_has_cursor {
            cols_to_draw
        } else {
            cells.len().min(cols_to_draw)
        };
        let mut run_x = 0usize;
        let mut run_w = 0usize;
        let mut run_color = 0u32;

        for col_idx in 0..pass1_limit {
            let px = pad_x + col_idx * cw;
            if px >= width {
                break;
            }

            let cell = cells.get(col_idx).copied().unwrap_or_default();
            let flags = cell.flags();
            if flags.contains(CellFlags::WIDE_SPACER) {
                continue;
            }

            let selected = sel_cols.is_some_and(|(lo, hi)| col_idx >= lo && col_idx <= hi);
            let is_solid_cursor = row_has_cursor
                && col_idx == cursor_col
                && cursor_style == CursorStyle::Block
                && focused;

            // Fast path: default background, not inverse, not selected, not block cursor.
            if !selected
                && !is_solid_cursor
                && cell.bg() == Color::DefaultBg
                && !flags.contains(CellFlags::INVERSE)
            {
                if run_w > 0 {
                    fill_rect(buf, width, height, run_x, py, run_w, ch, run_color);
                    run_w = 0;
                }
                continue;
            }

            let cell_span = if flags.contains(CellFlags::WIDE_CHAR) { 2 } else { 1 };
            let draw_w = cw * cell_span;

            let bg = if is_solid_cursor {
                config.cursor_color
            } else if selected {
                config.selection_bg
            } else if flags.contains(CellFlags::INVERSE) {
                resolve_fast(cell.fg(), config.foreground, config.background, palette)
            } else {
                resolve_fast(cell.bg(), config.foreground, config.background, palette)
            };

            if bg != config.background {
                let cell_bg_alpha = if is_solid_cursor { 255 } else { bg_alpha };
                let color_u32 = premul_argb(bg, cell_bg_alpha);
                if run_w > 0 && run_x + run_w == px && run_color == color_u32 {
                    run_w += draw_w;
                } else {
                    if run_w > 0 {
                        fill_rect(buf, width, height, run_x, py, run_w, ch, run_color);
                    }
                    run_x = px;
                    run_w = draw_w;
                    run_color = color_u32;
                }
            } else if run_w > 0 {
                fill_rect(buf, width, height, run_x, py, run_w, ch, run_color);
                run_w = 0;
            }
        }
        if run_w > 0 {
            fill_rect(buf, width, height, run_x, py, run_w, ch, run_color);
        }

        // Pass 2: draw glyphs, underlines, strikethroughs, and non-solid cursor overlays.
        let pass2_limit = if row_has_cursor {
            cols_to_draw
        } else {
            cells.len().min(cols_to_draw)
        };
        for col_idx in 0..pass2_limit {
            let px = pad_x + col_idx * cw;
            if px >= width {
                break;
            }

            let cell = cells.get(col_idx).copied().unwrap_or_default();
            let flags = cell.flags();
            let is_cursor_cell = row_has_cursor && col_idx == cursor_col;

            // Fast skip: plain space with no attributes and no cursor (majority of cells).
            let ch_c = cell.c();
            if ch_c == ' ' && flags == CellFlags::NONE && !is_cursor_cell {
                continue;
            }
            if flags.contains(CellFlags::WIDE_SPACER) {
                continue;
            }

            let cell_span = if flags.contains(CellFlags::WIDE_CHAR) { 2 } else { 1 };
            let draw_w = cw * cell_span;

            let is_solid_cursor =
                is_cursor_cell && cursor_style == CursorStyle::Block && focused;

            let fg = if is_solid_cursor {
                config.background
            } else if sel_cols.is_some_and(|(lo, hi)| col_idx >= lo && col_idx <= hi) {
                config.selection_fg
            } else if flags.contains(CellFlags::INVERSE) {
                resolve_fast(cell.bg(), config.foreground, config.background, palette)
            } else {
                let mut f = resolve_fast(cell.fg(), config.foreground, config.background, palette);
                if flags.contains(CellFlags::DIM) {
                    f = f.dimmed();
                }
                f
            };

            // Draw glyph
            if ch_c != ' ' && !flags.contains(CellFlags::HIDDEN) {
                let style = if flags.contains(CellFlags::BOLD) {
                    FontStyle::Bold
                } else if flags.contains(CellFlags::ITALIC) {
                    FontStyle::Italic
                } else {
                    FontStyle::Regular
                };

                let wide_slot = if ch_c.is_ascii() {
                    false
                } else {
                    cell_span == 2
                        || (col_idx + 1 < cols_to_draw
                            && cells.get(col_idx + 1).copied().unwrap_or_default().c() == ' '
                            && !cells
                                .get(col_idx + 1)
                                .is_some_and(|n| n.flags().contains(CellFlags::WIDE_SPACER))
                            && cells
                                .get(col_idx + 1)
                                .map_or(Color::DefaultBg, |n| n.bg())
                                == cell.bg())
                };

                let glyph = fonts.get_glyph_in_slot(ch_c, style, wide_slot);
                let gm = glyph.metrics;
                if gm.width > 0 && gm.height > 0 {
                    let gx_start = px as i32 + gm.xmin;
                    let gy_start = py as i32 + baseline + gm.y_offset;
                    // Clip the blit box once per glyph instead of per pixel.
                    let x0 = gx_start.max(0);
                    let y0 = gy_start.max(0);
                    let x1 = (gx_start + gm.width as i32).min(width as i32);
                    let y1 = (gy_start + gm.height as i32).min(height as i32);
                    if x0 < x1 && y0 < y1 {
                        let bitmap = &glyph.bitmap;
                        let src_x = (x0 - gx_start) as usize;
                        let span = (x1 - x0) as usize;
                        let fg_opaque = 0xFF00_0000
                            | ((fg.r as u32) << 16)
                            | ((fg.g as u32) << 8)
                            | (fg.b as u32);
                        let fg_rb = ((fg.r as u32) << 16) | (fg.b as u32);
                        let fg_ag = 0x00FF_0000 | (fg.g as u32);
                        for dst_y in y0..y1 {
                            let gy = (dst_y - gy_start) as usize;
                            let bmp_off = gy * gm.width + src_x;
                            let row_off = dst_y as usize * width + x0 as usize;
                            let dst_row = &mut buf[row_off..row_off + span];
                            let src_row = &bitmap[bmp_off..bmp_off + span];
                            for (dst, &cov) in dst_row.iter_mut().zip(src_row) {
                                if cov != 0 {
                                    *dst = blend_over_premul_prepared(
                                        *dst, fg_opaque, fg_rb, fg_ag, cov,
                                    );
                                }
                            }
                        }
                    }
                }
            }

            // Underline
            if flags.contains(CellFlags::UNDERLINE) {
                let uy = (py + ch.saturating_sub(2)).min(height - 1);
                fill_rect(buf, width, height, px, uy, draw_w, 1, premul_argb(fg, 255));
            }

            // Strikethrough
            if flags.contains(CellFlags::STRIKETHROUGH) {
                let sy = (py + ch / 2).min(height - 1);
                fill_rect(buf, width, height, px, sy, draw_w, 1, premul_argb(fg, 255));
            }

            // Cursor overlays (bar, underline, or hollow block when unfocused)
            if is_cursor_cell {
                let cur_u32 = premul_argb(config.cursor_color, 255);
                match cursor_style {
                    CursorStyle::Block if !focused => {
                        fill_rect(buf, width, height, px, py, draw_w, 1, cur_u32);
                        fill_rect(buf, width, height, px, py + ch.saturating_sub(1), draw_w, 1, cur_u32);
                        fill_rect(buf, width, height, px, py, 1, ch, cur_u32);
                        fill_rect(buf, width, height, px + draw_w.saturating_sub(1), py, 1, ch, cur_u32);
                    }
                    CursorStyle::Bar => {
                        fill_rect(buf, width, height, px, py, 2, ch, cur_u32);
                    }
                    CursorStyle::Underline => {
                        fill_rect(buf, width, height, px, py + ch.saturating_sub(2), draw_w, 2, cur_u32);
                    }
                    _ => {}
                }
            }
        }
    }

    let rects = damage_rects(paint, full, rows, grid_top, ch, width, height);

    // S5: inline images composite over the finished cell pass and under nothing. On
    // partial frames each visible image is clipped strictly to the painted damage rects
    // so unpainted bands are untouched and typing below an image (e.g. fastfetch) skips
    // image compositing altogether.
    if has_visible_images {
        let grid_clip_x0 = pad_x;
        let grid_clip_y0 = grid_top;
        let grid_clip_x1 = (pad_x + term.cols.saturating_mul(cw)).min(width);
        let grid_clip_y1 = (grid_top + term.rows.saturating_mul(ch)).min(height);

        for image in term.images() {
            if !image.draws_on_current_screen(term.in_alt_screen) {
                continue;
            }
            let Some(view_row) = term.image_view_top(image.line, image.rows()) else {
                continue;
            };
            let (x, y) = image_origin(
                image.col,
                view_row,
                cw,
                ch,
                pad_x,
                grid_top,
                image.pixels.placement,
            );
            let img_y0 = y;
            let img_y1 = y + image.pixels.placement.target_height as isize;
            if full {
                draw_image_premul(
                    buf,
                    width,
                    height,
                    x,
                    y,
                    (grid_clip_x0, grid_clip_y0, grid_clip_x1, grid_clip_y1),
                    &image.pixels,
                );
            } else {
                for &(_, ry, _, rh) in &rects {
                    let cy0 = (ry as usize).max(grid_clip_y0);
                    let cy1 = ((ry + rh) as usize).min(grid_clip_y1);
                    if cy0 >= cy1 || (cy1 as isize) <= img_y0 || (cy0 as isize) >= img_y1 {
                        continue;
                    }
                    draw_image_premul(
                        buf,
                        width,
                        height,
                        x,
                        y,
                        (grid_clip_x0, cy0, grid_clip_x1, cy1),
                        &image.pixels,
                    );
                }
            }
        }
    }

    // Subtle scrollback indicator on right edge when scrolled up
    draw_scroll_indicator(buf, width, height, config, indicator_geometry);

    if full || paint[0] {
        draw_bar(buf, width, height, bar, fonts, config);
    }

    // Universal top-right "COPIED" / "COPIED ALL" notification badge (above text, cursor, and inline images)
    if let Some(label) = toast {
        draw_toast(buf, width, height, fonts, label);
    }

    if has_carry {
        damage.carry[..bands].copy_from_slice(changed);
    }
    term.indicator_span = current_span;

    rects
}

/// Paints the scrollback thumb at its right-edge geometry, if visible.
fn draw_scroll_indicator(
    buf: &mut [u32],
    width: usize,
    height: usize,
    config: &Config,
    geometry: Option<(usize, usize)>,
) {
    let Some((thumb_y, thumb_h)) = geometry else {
        return;
    };
    let bar_w = 4usize.min(width);
    if bar_w == 0 || width < bar_w {
        return;
    }
    fill_rect(
        buf,
        width,
        height,
        width - bar_w,
        thumb_y,
        bar_w,
        thumb_h,
        premul_argb(config.selection_bg, 220),
    );
}

/// Bands touched by a pixel vertical span, for damage of the scroll indicator.
fn span_bands(
    y0: usize,
    y1: usize,
    rows: usize,
    grid_top: usize,
    ch: usize,
    height: usize,
) -> Option<(usize, usize)> {
    if y1 <= y0 {
        return None;
    }
    let bands = rows + 2;
    let mut span: Option<(usize, usize)> = None;
    for band in 0..bands {
        let (by0, by1) = band_pixels(band, rows, grid_top, ch, height);
        if by1 > by0 && by1 > y0 && by0 < y1 {
            span = Some(match span {
                Some((s, e)) => (s.min(band), e.max(band)),
                None => (band, band),
            });
        }
    }
    span
}

/// Merges the painted bands into pixel rectangles for `wl_surface.damage_buffer`.
fn damage_rects(
    paint: &[bool],
    full: bool,
    rows: usize,
    grid_top: usize,
    ch: usize,
    width: usize,
    height: usize,
) -> Vec<(i32, i32, i32, i32)> {
    if full {
        return vec![(0, 0, width as i32, height as i32)];
    }
    let mut rects = Vec::new();
    let bands = paint.len();
    let mut band = 0;
    while band < bands {
        if !paint[band] {
            band += 1;
            continue;
        }
        let start = band;
        while band + 1 < bands && paint[band + 1] {
            band += 1;
        }
        let (y0, _) = band_pixels(start, rows, grid_top, ch, height);
        let (_, y1) = band_pixels(band, rows, grid_top, ch, height);
        if y0 < y1 {
            rects.push((0, y0 as i32, width as i32, (y1 - y0) as i32));
        }
        band += 1;
    }
    rects
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::{DecodedImage, ImagePlacement};
    use crate::windows::Windows;

    fn decoded(
        width: usize,
        height: usize,
        rgba: &[u8],
        target_width: usize,
        target_height: usize,
    ) -> DecodedImage {
        DecodedImage {
            width,
            height,
            rgba: std::sync::Arc::new(rgba.to_vec()),
            placement: ImagePlacement {
                cols: 1,
                rows: 1,
                target_width,
                target_height,
                offset_x: 0,
                offset_y: 0,
            },
            source_rect: None,
        }
    }

    #[test]
    fn nearest_neighbour_scaling_maps_the_source_box_exactly() {
        // Identity.
        assert_eq!(nearest_source_index(3, 8, 8), 3);
        // Downscale 200 source pixels into 8 destination pixels.
        let down: Vec<usize> = (0..8).map(|dst| nearest_source_index(dst, 8, 200)).collect();
        assert_eq!(down, vec![0, 25, 50, 75, 100, 125, 150, 175]);
        // Non-integer ratio: 10 source pixels into 3 destination pixels (3.33 each).
        let non_integer: Vec<usize> = (0..3).map(|dst| nearest_source_index(dst, 3, 10)).collect();
        assert_eq!(non_integer, vec![0, 3, 6]);
        // Upscale 3 source pixels into 7 destination pixels (2.33 each).
        let up: Vec<usize> = (0..7).map(|dst| nearest_source_index(dst, 7, 3)).collect();
        assert_eq!(up, vec![0, 0, 0, 1, 1, 2, 2]);
        assert_eq!(nearest_source_index(0, 1, 0), 0, "an empty source never panics");
    }

    #[test]
    fn draw_image_scales_and_blends_into_the_buffer() {
        let mut buf = vec![0u32; 4 * 2];
        // A 2x1 image stretched into a 4x2 box: each source pixel covers two columns.
        let image = decoded(2, 1, &[255, 0, 0, 255, 0, 0, 255, 255], 4, 2);
        draw_image(&mut buf, 4, 2, 0, 0, (0, 0, 4, 2), &image);

        let red = Rgb::new(255, 0, 0).to_u32();
        let blue = Rgb::new(0, 0, 255).to_u32();
        assert_eq!(buf, vec![red, red, blue, blue, red, red, blue, blue]);
    }

    #[test]
    fn draw_image_blends_alpha_over_the_pixels_already_there() {
        let mut buf = vec![0u32; 1];
        let half_white = decoded(1, 1, &[255, 255, 255, 128], 1, 1);
        draw_image(&mut buf, 1, 1, 0, 0, (0, 0, 1, 1), &half_white);
        assert_eq!(
            buf[0],
            Rgb::new(128, 128, 128).to_u32(),
            "alpha 128 over black is a 50% blend, not a replacement"
        );

        // A fully transparent pixel leaves the cell background untouched.
        let mut buf = vec![Rgb::new(10, 20, 30).to_u32()];
        let clear = decoded(1, 1, &[255, 255, 255, 0], 1, 1);
        draw_image(&mut buf, 1, 1, 0, 0, (0, 0, 1, 1), &clear);
        assert_eq!(buf[0], Rgb::new(10, 20, 30).to_u32());
    }

    #[test]
    fn wide_nerd_icon_overflow_survives_next_cell_colored_background() {
        let Ok(mut fonts) = FontAtlas::load("OpenMono Nerd", 11.25, 0) else {
            return;
        };
        let mut config = Config::default();
        config.font_family = "OpenMono Nerd".to_string();
        config.font_size = 11.25;
        config.background_opacity = 1.0;
        config.window_padding_x = 8;
        config.window_padding_y = 5;

        let cw = fonts.cell_width;
        let ch = fonts.cell_height;
        let cols = 72usize;
        let rows = 3usize;
        let width = cols * cw + config.window_padding_x as usize * 2;
        let height = (rows + 1) * ch + config.window_padding_y as usize * 2;

        let mut term = Terminal::new(
            cols,
            rows,
            100,
            config.cursor_style,
            config.foreground,
            config.background,
        );
        term.cursor.visible = true;
        let prompt_bytes = if let Ok(p) = std::env::var("PHANTTY_PROMPT_BYTES_FILE") {
            std::fs::read(p).expect("read prompt bytes")
        } else {
            // Exact Starship prompt matching starship.toml
            concat!(
                "\x1b[38;2;104;104;114m ╭─",
                "\x1b[38;2;10;10;10;48;2;208;208;214m \u{F303} ",
                "\x1b[38;2;208;208;214;49m\u{E0B0}",
                "\x1b[38;2;208;208;214m \u{F07C} ",
                "\x1b[1;38;2;208;208;214m~/demo ",
                "\x1b[0;38;2;0;0;0;48;2;196;154;14m\u{E0B0}",
                "\x1b[1;38;2;10;10;10;48;2;196;154;14m on \u{F1D3} \u{F418} master !1 ",
                "\x1b[0;38;2;124;124;136m·················",
                "\x1b[1;38;2;229;184;26;48;2;184;18;20m 1 × ",
                "\x1b[0;38;2;208;208;214;48;2;184;18;20m\u{E0B2}",
                "\x1b[1;38;2;10;10;10;48;2;208;208;214m at 19:53 \x1b[0m\r\n",
                "\x1b[38;2;104;104;114m ╰─\x1b[0m "
            )
            .as_bytes()
            .to_vec()
        };
        term.process_bytes(&prompt_bytes);
        term.mark_all_dirty();

        let windows = Windows::new();
        let bar = windows.bar_row(term.cols);
        let mut carry = vec![false; term.rows + 2];
        let mut buf = vec![0u32; width * height];
        render_terminal(
            &mut buf,
            width,
            height,
            &mut term,
            &mut fonts,
            &config,
            true,
            None,
            &bar,
            FrameDamage {
                bar_rebuilt: true,
                carry: &mut carry,
            },
        );

        // Col 4 is U+F303 (Arch icon) on silver (#d0d0d6); col 5 is the trailing space
        // on the same silver background. Because backgrounds are drawn before glyphs,
        // dark ink pixels from U+F303 must be present inside col 5.
        let grid_top = config.window_padding_y as usize + ch;
        let col5_x0 = config.window_padding_x as usize + 5 * cw;
        let silver = premul_argb(Rgb::new(0xD0, 0xD0, 0xD6), 255);
        let mut ink_in_col5 = 0usize;
        for y in grid_top..grid_top + ch {
            for x in col5_x0..col5_x0 + cw {
                if buf[y * width + x] != silver {
                    ink_in_col5 += 1;
                }
            }
        }
        assert!(
            ink_in_col5 > 0,
            "wide Nerd Font icon ink in the trailing space cell must not be erased by cell background"
        );

        if let Ok(path) = std::env::var("PHANTTY_PREVIEW_PNG") {
            let file = std::fs::File::create(&path).expect("create preview png");
            let mut encoder = png::Encoder::new(file, width as u32, height as u32);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("png header");
            let mut rgba = Vec::with_capacity(width * height * 4);
            for px in &buf {
                let r = ((px >> 16) & 0xFF) as u8;
                let g = ((px >> 8) & 0xFF) as u8;
                let b = (px & 0xFF) as u8;
                rgba.extend_from_slice(&[r, g, b, 255]);
            }
            writer.write_image_data(&rgba).expect("png data");
        }
    }

    #[test]
    fn image_origin_adds_the_padding_and_the_letterbox_offset() {
        let placement = ImagePlacement {
            cols: 2,
            rows: 3,
            target_width: 16,
            target_height: 24,
            offset_x: 4,
            offset_y: 6,
        };
        assert_eq!(
            image_origin(5, 2, 8, 16, 3, 7, placement),
            // pad_x + col*cell_width + offset_x, pad_y + row*cell_height + offset_y
            (3 + 5 * 8 + 4, 7 + 2 * 16 + 6),
            "an image at column 5, viewport row 2, inside the padded window"
        );
        assert_eq!(
            image_origin(0, -1, 8, 16, 3, 7, placement).1,
            7 - 16 + 6,
            "an image starting above the viewport keeps its signed pixel offset"
        );
    }

    #[test]
    fn draw_image_clips_at_the_viewport_edges() {
        let mut buf = vec![0u32; 4 * 2];
        let green = Rgb::new(0, 255, 0).to_u32();
        let image = decoded(2, 2, &[0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255], 2, 2);
        // Anchored at (3, 1) of a 4x2 viewport: exactly one pixel is inside the clip rect.
        draw_image(&mut buf, 4, 2, 3, 1, (0, 0, 4, 2), &image);
        assert_eq!(buf[3 + 4], green, "the last visible pixel is drawn");
        assert_eq!(
            buf.iter().filter(|px| **px == green).count(),
            1,
            "nothing outside the viewport is touched"
        );

        // The same image starting above the viewport draws only its lower rows.
        let mut buf = vec![0u32; 4 * 2];
        draw_image(&mut buf, 4, 2, 0, -1, (0, 0, 4, 2), &image);
        assert_eq!(buf[0], green, "row 0 shows the image's second row");
        assert_eq!(buf[4], 0, "the rows below the image stay empty");
    }

    #[test]
    fn draw_image_respects_source_rect_crop() {
        let mut buf = vec![0u32; 2];
        // 2x2 image: top row red, bottom row blue.
        let mut image = decoded(
            2,
            2,
            &[
                255, 0, 0, 255, 255, 0, 0, 255, // row 0: red
                0, 0, 255, 255, 0, 0, 255, 255, // row 1: blue
            ],
            2,
            1,
        );
        image.source_rect = Some((0, 1, 2, 1));
        draw_image(&mut buf, 2, 1, 0, 0, (0, 0, 2, 1), &image);
        let blue = Rgb::new(0, 0, 255).to_u32();
        assert_eq!(buf, vec![blue, blue]);
    }

    #[test]
    fn char_columns_agrees_with_unicode_width_for_printable_ascii() {
        for byte in 0x20u8..=0x7E {
            let c = char::from(byte);
            assert_eq!(
                char_columns(c),
                UnicodeWidthChar::width(c).unwrap_or(0),
                "{c:?}"
            );
        }
    }

    #[test]
    fn agent_tints_are_orange_pink_and_blue_and_no_shell_reuses_them() {
        let config = Config::default();
        let agents = [Tint::Claude, Tint::Pi, Tint::Agy].map(|t| tint_color(t, &config));
        assert_eq!(agents[0], Rgb::new(0xD9, 0x77, 0x57));
        assert_eq!(agents[1], Rgb::new(0xF4, 0x8F, 0xB1));
        assert_eq!(agents[2], config.palette[12]);
        for slot in 0..SHELL_TINTS {
            assert!(!agents.contains(&tint_color(Tint::Shell(slot), &config)));
        }
    }

    #[test]
    fn premul_argb_and_blend_keep_foreground_opaque_over_translucent_bg() {
        let bg = premul_argb(Rgb::new(40, 44, 52), 194);
        assert_eq!((bg >> 24) & 0xFF, 194, "background alpha must be 76% (194/255)");
        let full_fg = blend_over_premul(bg, Rgb::new(255, 255, 255), 255);
        assert_eq!(full_fg, 0xFFFF_FFFF, "fully covered glyph pixel must be 100% opaque white");
        let zero_fg = blend_over_premul(bg, Rgb::new(255, 255, 255), 0);
        assert_eq!(zero_fg, bg, "zero coverage leaves translucent background untouched");
    }

    #[test]
    fn draw_toast_renders_black_box_with_white_border_top_right() {
        let mut fonts = FontAtlas::load("monospace", 14.0, 0).expect("system monospace font");
        let (w, h) = (320usize, 120usize);
        for label in ["COPIED", "COPIED ALL"] {
            let mut buf = vec![0xC228_2C34u32; w * h];
            draw_toast(&mut buf, w, h, &mut fonts, label);

            let cw = fonts.cell_width.max(1);
            let ch = fonts.cell_height.max(1);
            let box_w = label.chars().count() * cw + 24 + 2;
            let box_h = ch + 12 + 2;
            let x0 = w - (box_w + 12);
            let y0 = 12;

            // Top-left and bottom-right corners of the badge are pure opaque white border.
            assert_eq!(buf[y0 * w + x0], 0xFFFF_FFFF);
            assert_eq!(buf[(y0 + box_h - 1) * w + (x0 + box_w - 1)], 0xFFFF_FFFF);
            // Interior padding pixel is pure opaque black.
            assert_eq!(buf[(y0 + 2) * w + (x0 + 2)], 0xFF00_0000);
            // Pixel outside the badge remains untouched translucent background.
            assert_eq!(buf[0], 0xC228_2C34);
        }
    }

    /// A terminal with the default theme, sized to the given cell grid.
    fn test_term(cols: usize, rows: usize) -> Terminal {
        let config = Config::default();
        Terminal::new(
            cols,
            rows,
            100,
            CursorStyle::Block,
            config.foreground,
            config.background,
        )
    }

    /// Framebuffer size that fits the bar, every terminal row and the padding.
    fn test_canvas(term: &Terminal, fonts: &FontAtlas, config: &Config) -> (usize, usize) {
        let cw = fonts.cell_width.max(1);
        let ch = fonts.cell_height.max(1);
        (
            config.window_padding_x as usize * 2 + term.cols * cw,
            config.window_padding_y as usize * 2 + ch * (term.rows + 1),
        )
    }

    #[test]
    fn one_character_change_touches_only_its_row_band() {
        let config = Config::default();
        let mut fonts = FontAtlas::load("monospace", 14.0, 0).expect("system monospace font");
        let mut term = test_term(20, 6);
        let mut windows = Windows::new();
        windows.push("bash", "/usr/bin/bash");
        let bar = windows.bar_row(term.cols);
        let (width, height) = test_canvas(&term, &fonts, &config);
        let bands = term.rows + 2;
        let mut carry = vec![false; bands];
        let mut buf = vec![0u32; width * height];

        // Reference frame: the full repaint of an empty terminal.
        render_terminal(
            &mut buf, width, height, &mut term, &mut fonts, &config, true, None, &bar,
            FrameDamage { bar_rebuilt: true, carry: &mut carry },
        );
        let before = buf.clone();

        // The buffer already holds the reference frame, so nothing is carried.
        carry.fill(false);
        term.process_bytes(b"x");
        render_terminal(
            &mut buf, width, height, &mut term, &mut fonts, &config, true, None, &bar,
            FrameDamage { bar_rebuilt: false, carry: &mut carry },
        );

        let ch = fonts.cell_height.max(1);
        let grid_top = config.window_padding_y as usize + ch;
        let band_range = |band: usize| -> (usize, usize) {
            let (y0, y1) = if band == 0 {
                (0, grid_top)
            } else if band <= term.rows {
                (grid_top + (band - 1) * ch, grid_top + band * ch)
            } else {
                (grid_top + term.rows * ch, height)
            };
            (y0.min(height), y1.min(height))
        };
        for band in 0..bands {
            let (y0, y1) = band_range(band);
            let changed = (y0..y1).any(|y| {
                (0..width).any(|x| buf[y * width + x] != before[y * width + x])
            });
            if band == 1 {
                assert!(changed, "the row holding the written character and the cursor");
            } else {
                assert!(!changed, "band {band} must keep its pixels");
            }
        }
    }

    #[test]
    fn the_bar_band_is_repainted_only_when_the_bar_rebuilt() {
        let config = Config::default();
        let mut fonts = FontAtlas::load("monospace", 14.0, 0).expect("system monospace font");
        let mut term = test_term(20, 6);
        // No cursor and no terminal changes: only the bar flag can dirty a band.
        term.cursor.visible = false;
        let mut windows = Windows::new();
        windows.push("bash", "/usr/bin/bash");
        let bar = windows.bar_row(term.cols);
        let (width, height) = test_canvas(&term, &fonts, &config);
        let bands = term.rows + 2;
        let mut carry = vec![false; bands];
        let mut buf = vec![0u32; width * height];

        render_terminal(
            &mut buf, width, height, &mut term, &mut fonts, &config, true, None, &bar,
            FrameDamage { bar_rebuilt: true, carry: &mut carry },
        );
        carry.fill(false);

        let ch = fonts.cell_height.max(1);
        let grid_top = config.window_padding_y as usize + ch;
        let bar_band = &mut buf[..grid_top * width];
        let sentinel = 0xDEAD_BEEFu32;
        bar_band.fill(sentinel);

        render_terminal(
            &mut buf, width, height, &mut term, &mut fonts, &config, true, None, &bar,
            FrameDamage { bar_rebuilt: false, carry: &mut carry },
        );
        assert!(
            buf[..grid_top * width].iter().all(|&px| px == sentinel),
            "an unchanged bar leaves its band untouched"
        );

        render_terminal(
            &mut buf, width, height, &mut term, &mut fonts, &config, true, None, &bar,
            FrameDamage { bar_rebuilt: true, carry: &mut carry },
        );
        assert!(
            buf[..grid_top * width].iter().any(|&px| px != sentinel),
            "a rebuilt bar repaints its band"
        );
    }

    #[test]
    fn a_disappearing_toast_repaints_the_corner_it_covered() {
        let config = Config::default();
        let mut fonts = FontAtlas::load("monospace", 14.0, 0).expect("system monospace font");
        let mut term = test_term(20, 6);
        term.cursor.visible = false;
        // An empty bar keeps the corner background plain.
        let bar = BarRow::default();
        let (width, height) = test_canvas(&term, &fonts, &config);
        let bands = term.rows + 2;
        let mut carry = vec![false; bands];
        let mut buf = vec![0u32; width * height];

        render_terminal(
            &mut buf, width, height, &mut term, &mut fonts, &config, true, Some("COPIED"), &bar,
            FrameDamage { bar_rebuilt: false, carry: &mut carry },
        );
        let cw = fonts.cell_width.max(1);
        let box_w = "COPIED".chars().count() * cw + 24 + 2;
        let x0 = width - (box_w + 12);
        let corner = 14 * width + x0 + 2;
        assert_eq!(buf[corner], 0xFF00_0000, "the toast interior is opaque black");

        // As `App::redraw` does when the toast label changes.
        term.mark_all_dirty();
        render_terminal(
            &mut buf, width, height, &mut term, &mut fonts, &config, true, None, &bar,
            FrameDamage { bar_rebuilt: false, carry: &mut carry },
        );
        let bg_alpha = (config.background_opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
        assert_eq!(
            buf[corner],
            premul_argb(config.background, bg_alpha),
            "the corner returns to the background once the toast is gone"
        );
    }

    #[test]
    fn a_carried_row_reaches_the_alternate_buffer() {
        let config = Config::default();
        let mut fonts = FontAtlas::load("monospace", 14.0, 0).expect("system monospace font");
        let mut term = test_term(20, 6);
        term.cursor.visible = false;
        let bar = BarRow::default();
        let (width, height) = test_canvas(&term, &fonts, &config);
        let bands = term.rows + 2;
        let mut carry = vec![false; bands];
        let (mut first, mut second) = (vec![0u32; width * height], vec![0u32; width * height]);

        // Frame 1 paints `first` whole.
        render_terminal(
            &mut first, width, height, &mut term, &mut fonts, &config, true, None, &bar,
            FrameDamage { bar_rebuilt: true, carry: &mut carry },
        );
        // Frame 2 changes row 0 and paints `second`.
        term.process_bytes(b"x");
        render_terminal(
            &mut second, width, height, &mut term, &mut fonts, &config, true, None, &bar,
            FrameDamage { bar_rebuilt: false, carry: &mut carry },
        );
        // Frame 3 changes nothing: `first` must still receive frame 2's row.
        render_terminal(
            &mut first, width, height, &mut term, &mut fonts, &config, true, None, &bar,
            FrameDamage { bar_rebuilt: false, carry: &mut carry },
        );

        // A full repaint of the same state is the reference both buffers must match.
        term.mark_all_dirty();
        let mut reference = vec![0u32; width * height];
        render_terminal(
            &mut reference, width, height, &mut term, &mut fonts, &config, true, None, &bar,
            FrameDamage { bar_rebuilt: true, carry: &mut carry },
        );
        assert_eq!(first, reference, "the older buffer receives the carried row");
        assert_eq!(second, reference, "the newer buffer is already current");
    }
}

/// Measurement-only probe: times one full 1920x1080 frame and prints the numbers.
/// It asserts nothing about the timings (thresholds are flaky); it exists to answer
/// "which part of a frame dominates" with observed values.
#[cfg(test)]
mod perf_probe {
    use super::*;
    use crate::term::Terminal;
    use crate::windows::Windows;
    use std::time::{Duration, Instant};

    /// The real window this probe measures.
    const WIDTH: usize = 1920;
    const HEIGHT: usize = 1080;
    /// Frames per timed loop.
    const ITERS: usize = 100;

    /// Realistic screen content: prose, code, CJK wide characters, coloured
    /// backgrounds, styled text. One line per row, never long enough to wrap.
    fn realistic_script(term_rows: usize) -> String {
        let lines = (term_rows * 3 / 4).max(8);
        let mut script = String::with_capacity(lines * 96);
        for i in 0..lines {
            match i % 7 {
                0 => script.push_str(
                    "fn main() { let cells = grid.len(); println!(\"{cells} cells at {row},{col}\"); }\r\n",
                ),
                1 => script.push_str(
                    "    日本語のテキスト  mixed CJK and ASCII  漢字テスト  ワイド文字\r\n",
                ),
                2 => script.push_str(
                    "\x1b[44m blue background \x1b[0m plain text \x1b[41m red background \x1b[0m normal\r\n",
                ),
                3 => script.push_str(
                    "$ cargo test --release perf_probe_frame_cost -- --nocapture\r\n",
                ),
                4 => script.push_str(
                    "warning: unused variable: `width` --> src/renderer.rs:123:9\r\n",
                ),
                5 => script.push_str(
                    "\x1b[1mbold\x1b[0m \x1b[4munderline\x1b[0m \x1b[3mitalic\x1b[0m  tabs\tand\tspaces   trailing\r\n",
                ),
                _ => script.push_str(
                    "  let frame = render_terminal(buf, width, height, term, fonts, config);\r\n",
                ),
            }
        }
        script
    }

    /// (mean, min, max) microseconds of a sample.
    fn stats(times: &[Duration]) -> (f64, f64, f64) {
        let us = |d: Duration| d.as_secs_f64() * 1e6;
        let mean = times.iter().map(|d| us(*d)).sum::<f64>() / times.len() as f64;
        let min = times.iter().map(|d| us(*d)).fold(f64::INFINITY, f64::min);
        let max = times.iter().map(|d| us(*d)).fold(0.0, f64::max);
        (mean, min, max)
    }

    /// The terminal, font and bar every probe measures, built exactly as the app
    /// builds them for the user's window settings.
    struct ProbeSetup {
        config: Config,
        fonts: FontAtlas,
        font_used: String,
        term: Terminal,
        windows: Windows,
    }

    fn probe_setup() -> ProbeSetup {
        let config = Config {
            font_family: String::from("OpenMono Nerd"),
            font_size: 11.25,
            window_padding_x: 8,
            window_padding_y: 5,
            ..Config::default()
        };

        // The user's font, falling back to monospace only when it is missing.
        let (fonts, font_used) = match FontAtlas::load(
            &config.font_family,
            config.font_size,
            config.line_trim as usize,
        ) {
            Ok(f) => (f, config.font_family.clone()),
            Err(e) => {
                println!(
                    "font '{}' unavailable ({}); falling back to monospace",
                    config.font_family, e
                );
                (
                    FontAtlas::load("monospace", config.font_size, 0)
                        .expect("system monospace font"),
                    String::from("monospace"),
                )
            }
        };

        let cw = fonts.cell_width.max(1);
        let ch = fonts.cell_height.max(1);
        let pad_x = config.window_padding_x as usize;
        let pad_y = config.window_padding_y as usize;
        let cols = (WIDTH - 2 * pad_x) / cw;
        let screen_rows = (HEIGHT - 2 * pad_y) / ch;
        // The bar owns screen row 0, exactly as in `App::new`.
        let term_rows = screen_rows.saturating_sub(1).max(1);

        let mut term = Terminal::new(
            cols,
            term_rows,
            config.scrollback_limit,
            config.cursor_style,
            config.foreground,
            config.background,
        );
        term.process_bytes(realistic_script(term_rows).as_bytes());

        let mut windows = Windows::new();
        windows.push("bash", "/usr/bin/bash");
        windows.push("nvim src/renderer.rs", "nvim");
        windows.push("cargo test", "cargo");
        ProbeSetup { config, fonts, font_used, term, windows }
    }

    #[test]
    fn perf_probe_frame_cost() {
        let ProbeSetup { config, mut fonts, font_used, mut term, windows } = probe_setup();
        let cw = fonts.cell_width.max(1);
        let ch = fonts.cell_height.max(1);
        let baseline = fonts.baseline;
        let pad_x = config.window_padding_x as usize;
        let pad_y = config.window_padding_y as usize;
        let cols = term.cols;
        let screen_rows = term.rows + 1;
        let bar = windows.bar_row(term.cols);

        // One buffer, reused by every frame, as the app does.
        let mut buf = vec![0u32; WIDTH * HEIGHT];
        let bands = term.rows + 2;
        let mut carry = vec![false; bands];

        // Every iteration is forced to a full repaint: a warm frame would only
        // touch the dirty rows and stop measuring a full frame. Warm start would
        // also hide the glyph rasterization, so the cold frame stays separate and
        // is reported explicitly.
        let mut render_times = Vec::with_capacity(ITERS);
        for _ in 0..ITERS {
            term.mark_all_dirty();
            let t = Instant::now();
            render_terminal(
                &mut buf, WIDTH, HEIGHT, &mut term, &mut fonts, &config, true, None, &bar,
                FrameDamage { bar_rebuilt: true, carry: &mut carry },
            );
            render_times.push(t.elapsed());
        }

        let mut bar_times = Vec::with_capacity(ITERS);
        for _ in 0..ITERS {
            let t = Instant::now();
            draw_bar(&mut buf, WIDTH, HEIGHT, &bar, &mut fonts, &config);
            bar_times.push(t.elapsed());
        }

        // The bar model build (layout + allocations), for reference.
        let mut model_times = Vec::with_capacity(ITERS);
        let mut model_width = 0usize;
        for _ in 0..ITERS {
            let t = Instant::now();
            let row = std::hint::black_box(windows.bar_row(term.cols));
            model_width = model_width.wrapping_add(row.width());
            model_times.push(t.elapsed());
        }
        std::hint::black_box(model_width);

        // Keep the painted buffer observable so the loops cannot be optimized away.
        let checksum = buf.iter().fold(0u64, |acc, px| acc.wrapping_add(*px as u64));
        std::hint::black_box(checksum);

        let (r_mean, r_min, r_max) = stats(&render_times);
        let (b_mean, b_min, b_max) = stats(&bar_times);
        let (m_mean, m_min, m_max) = stats(&model_times);
        let cells = term.cols * term.rows;
        let first = render_times[0].as_secs_f64() * 1e6;
        let warm = render_times[1..].iter().map(|d| d.as_secs_f64() * 1e6).sum::<f64>()
            / (ITERS - 1) as f64;

        println!("---- phantty frame cost probe ({} iterations) ----", ITERS);
        println!(
            "font: {} {:.2}  (cell {}x{}, baseline {})",
            font_used, fonts.font_size, cw, ch, baseline
        );
        println!(
            "window: {}x{}, padding {}x{} -> screen {} cols x {} rows, terminal grid {}x{}",
            WIDTH, HEIGHT, pad_x, pad_y, cols, screen_rows, term.cols, term.rows
        );
        println!(
            "buffer: {:.2} MB ({} pixels x 4 bytes)",
            (WIDTH * HEIGHT * 4) as f64 / 1e6,
            WIDTH * HEIGHT
        );
        println!("bar row: {} segments, {} columns", bar.segments.len(), bar.width());
        println!(
            "render_terminal: {:>9.1} us/iter  (min {:>9.1}, max {:>9.1}; cold first {:>9.1}, warm {:>9.1})",
            r_mean, r_min, r_max, first, warm
        );
        println!(
            "draw_bar:        {:>9.1} us/iter  (min {:>9.1}, max {:>9.1})",
            b_mean, b_min, b_max
        );
        println!(
            "bar model build: {:>9.1} us/iter  (min {:>9.1}, max {:>9.1})",
            m_mean, m_min, m_max
        );
        println!(
            "cells painted per frame: {}  ->  {:.1} ns/cell",
            cells,
            r_mean * 1000.0 / cells as f64
        );
        println!(
            "per-frame share: render {:.1}%, bar blit {:.1}%, model {:.1}%",
            100.0 * r_mean / (r_mean + b_mean + m_mean),
            100.0 * b_mean / (r_mean + b_mean + m_mean),
            100.0 * m_mean / (r_mean + b_mean + m_mean)
        );
        println!("---- end probe (no timing assertions) ----");
    }

    /// Full repaint against a frame where exactly one row is dirty, in the same
    /// window. The cursor is hidden so the always-repainted cursor row does not
    /// turn the one-row frame into two.
    #[test]
    fn perf_probe_dirty_row_cost() {
        let ProbeSetup { config, mut fonts, mut term, windows, .. } = probe_setup();
        let bar = windows.bar_row(term.cols);
        let bands = term.rows + 2;
        let mut carry = vec![false; bands];
        let mut buf = vec![0u32; WIDTH * HEIGHT];
        term.cursor.visible = false;

        let mut full_times = Vec::with_capacity(ITERS);
        for _ in 0..ITERS {
            term.mark_all_dirty();
            let t = Instant::now();
            render_terminal(
                &mut buf, WIDTH, HEIGHT, &mut term, &mut fonts, &config, true, None, &bar,
                FrameDamage { bar_rebuilt: true, carry: &mut carry },
            );
            full_times.push(t.elapsed());
        }

        // Exactly one dirty row per iteration, in the middle of the grid. The
        // first partial frame starts with no carried bands; every later one
        // carries the previous frame's single row, as the app does.
        let row = term.rows / 2;
        carry.fill(false);
        let mut one_times = Vec::with_capacity(ITERS);
        for _ in 0..ITERS {
            term.grid[row].dirty = true;
            let t = Instant::now();
            render_terminal(
                &mut buf, WIDTH, HEIGHT, &mut term, &mut fonts, &config, true, None, &bar,
                FrameDamage { bar_rebuilt: false, carry: &mut carry },
            );
            one_times.push(t.elapsed());
        }

        // Keep the painted buffer observable so the loops cannot be optimized away.
        let checksum = buf.iter().fold(0u64, |acc, px| acc.wrapping_add(*px as u64));
        std::hint::black_box(checksum);

        let (f_mean, f_min, f_max) = stats(&full_times);
        let (o_mean, o_min, o_max) = stats(&one_times);
        println!("---- phantty dirty-row probe ({} iterations) ----", ITERS);
        println!(
            "full repaint:  {:>9.1} us/iter  (min {:>9.1}, max {:>9.1})",
            f_mean, f_min, f_max
        );
        println!(
            "one dirty row: {:>9.1} us/iter  (min {:>9.1}, max {:>9.1})",
            o_mean, o_min, o_max
        );
        println!("speedup: {:.1}x", f_mean / o_mean.max(f64::MIN_POSITIVE));
        println!("---- end probe (no timing assertions) ----");
    }
}

#[cfg(test)]
mod fast_path_tests {
    use super::*;
    use crate::term::{GridPoint, Selection};
    use crate::windows::Windows;

    fn setup(cols: usize, rows: usize) -> (Config, FontAtlas, Terminal, Windows) {
        let config = Config {
            window_padding_x: 4,
            window_padding_y: 4,
            ..Config::default()
        };
        let fonts = FontAtlas::load("monospace", config.font_size, 0).expect("monospace font");
        let term = Terminal::new(
            cols,
            rows,
            100,
            CursorStyle::Block,
            config.foreground,
            config.background,
        );
        (config, fonts, term, Windows::new())
    }

    fn canvas(term: &Terminal, fonts: &FontAtlas, config: &Config) -> (usize, usize) {
        let cw = fonts.cell_width.max(1);
        let ch = fonts.cell_height.max(1);
        (
            config.window_padding_x as usize * 2 + term.cols * cw,
            config.window_padding_y as usize * 2 + ch * (term.rows + 1),
        )
    }

    fn fixture(term: &mut Terminal) {
        // Wide chars, coloured backgrounds, inverse, underline, dim, indexed and
        // truecolor cells, a selection and a visible block cursor.
        term.process_bytes(
            b"\x1b[1;1Hplain \xe6\x97\xa5\xe6\x9c\xac\xe8\xaa\x9e tail\r\n\
              \x1b[2;1H\x1b[44m blue bg \x1b[0m\x1b[7minverse\x1b[0m \x1b[4munder\x1b[0m \x1b[2mdim\x1b[0m\r\n\
              \x1b[3;1H\x1b[38;2;200;30;40m\x1b[48;2;10;20;30mtruecolor\x1b[0m \x1b[38;5;208mindexed\x1b[0m\r\n\
              \x1b[4;1H\x1b[38;5;250mgray\x1b[0m trailing spaces\r\n",
        );
        term.selection = Some(Selection {
            start: GridPoint { line: 0, col: 2 },
            end: GridPoint { line: 1, col: 4 },
        });
        term.cursor.row = 2;
        term.cursor.col = 3;
        term.cursor.visible = true;
    }

    #[allow(clippy::too_many_arguments)]
    fn render(
        buf: &mut [u32],
        w: usize,
        h: usize,
        term: &mut Terminal,
        fonts: &mut FontAtlas,
        config: &Config,
        bar: &crate::windows::BarRow,
        carry: &mut [bool],
        bar_rebuilt: bool,
    ) {
        render_terminal_damage(
            buf, w, h, term, fonts, config, true, None, bar, bar_rebuilt, carry,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn render_terminal_damage(
        buf: &mut [u32],
        w: usize,
        h: usize,
        term: &mut Terminal,
        fonts: &mut FontAtlas,
        config: &Config,
        focused: bool,
        toast: Option<&str>,
        bar: &crate::windows::BarRow,
        bar_rebuilt: bool,
        carry: &mut [bool],
    ) {
        render_terminal(
            buf,
            w,
            h,
            term,
            fonts,
            config,
            focused,
            toast,
            bar,
            FrameDamage { bar_rebuilt, carry },
        );
    }

    #[test]
    fn resolve_fast_matches_resolve_color_for_every_variant() {
        let cfg = Config::default();
        let fg = cfg.foreground;
        let bg = cfg.background;
        for i in 0..=255u8 {
            assert_eq!(
                resolve_fast(Color::Indexed(i), fg, bg, &cfg.palette),
                resolve_color(Color::Indexed(i), fg, bg, &cfg.palette),
                "indexed color {i}"
            );
        }
        assert_eq!(resolve_fast(Color::DefaultFg, fg, bg, &cfg.palette), fg);
        assert_eq!(resolve_fast(Color::DefaultBg, fg, bg, &cfg.palette), bg);
        let rgb = Rgb::new(1, 2, 3);
        assert_eq!(resolve_fast(Color::Rgb(rgb), fg, bg, &cfg.palette), rgb);
    }

    #[test]
    fn selected_cols_matches_is_selected_for_every_cell_and_selection() {
        let (_config, _fonts, mut term, _windows) = setup(6, 4);
        term.process_bytes(b"aaaaaa\r\nbbbbbb\r\ncccccc\r\ndddddd");
        let selections = [
            (0usize, 0usize, 0usize, 0usize),
            (0, 2, 0, 4),
            (0, 4, 0, 2),
            (0, 2, 2, 3),
            (1, 0, 3, 5),
            (3, 4, 3, 4),
        ];
        for (start_row, start_col, end_row, end_col) in selections {
            term.selection = Some(Selection {
                start: GridPoint { line: start_row, col: start_col },
                end: GridPoint { line: end_row, col: end_col },
            });
            let ordered = term.selection.map(|s| s.ordered());
            for row in 0..term.rows {
                let cols = selected_cols(ordered.unwrap(), row, term.cols);
                for col in 0..term.cols {
                    let expected = term.is_selected(row, col);
                    let got = cols.is_some_and(|(lo, hi)| col >= lo && col <= hi);
                    assert_eq!(
                        expected, got,
                        "selection ({start_row},{start_col})..({end_row},{end_col}) row {row} col {col}"
                    );
                }
            }
        }
    }

    #[test]
    fn full_and_partial_and_repeated_renders_are_byte_identical() {
        let (config, mut fonts, mut term, windows) = setup(40, 8);
        fixture(&mut term);
        let (w, h) = canvas(&term, &fonts, &config);
        let bar = windows.bar_row(term.cols);
        let bands = term.rows + 2;

        // Reference: fresh buffer, full repaint.
        let mut reference = vec![0u32; w * h];
        let mut carry = vec![false; bands];
        term.mark_all_dirty();
        render(&mut reference, w, h, &mut term, &mut fonts, &config, &bar, &mut carry, true);

        // A second full repaint over a buffer full of garbage must match it.
        let mut other = vec![0xDEAD_BEEFu32; w * h];
        term.mark_all_dirty();
        render(&mut other, w, h, &mut term, &mut fonts, &config, &bar, &mut carry, true);
        assert_eq!(reference, other, "full repaint must not depend on the previous pixels");

        // A partial repaint of one row, over a buffer whose rows in the painted
        // bands were wiped, must restore exactly the full-repaint pixels.
        let ch = fonts.cell_height;
        let grid_top = config.window_padding_y as usize + ch;
        for band in 2..=5usize {
            let (y0, y1) = band_pixels(band, term.rows, grid_top, ch, h);
            other[y0 * w..y1 * w].fill(0xDEAD_BEEF);
        }
        term.grid[3].dirty = true;
        carry.fill(false);
        render(&mut other, w, h, &mut term, &mut fonts, &config, &bar, &mut carry, false);
        assert_eq!(reference, other, "one-row partial repaint must equal the full repaint");

        // The carried-bands path (alternate buffer): a fully wiped buffer with
        // every carry flag set must be restored by a partial repaint too.
        let mut carried = vec![0xDEAD_BEEFu32; w * h];
        carry.fill(true);
        render(&mut carried, w, h, &mut term, &mut fonts, &config, &bar, &mut carry, false);
        assert_eq!(reference, carried, "carried partial repaint must equal the full repaint");
    }

    #[test]
    fn glyph_ink_is_clipped_at_the_viewport_edges_without_panicking() {
        let (config, mut fonts, mut term, windows) = setup(8, 3);
        term.process_bytes(b"\x1b[1;8H\xe6\x97\xa5\r\n\x1b[3;1H\x1b[4m_\x1b[0m");
        let (w, h) = canvas(&term, &fonts, &config);
        let bar = windows.bar_row(term.cols);
        let bands = term.rows + 2;
        let mut carry = vec![false; bands];
        let mut buf = vec![0u32; w * h];
        term.mark_all_dirty();
        render(&mut buf, w, h, &mut term, &mut fonts, &config, &bar, &mut carry, true);
        // A wide glyph placed in the last column overflows the right edge; the
        // renderer must simply clip it.
        assert!(buf.iter().any(|&px| px != 0));
    }

    #[test]
    fn damage_rects_cover_only_painted_bands_and_clip_to_the_canvas() {
        let full = damage_rects(&[true, true], true, 2, 10, 5, 20, 30);
        assert_eq!(full, vec![(0, 0, 20, 30)]);
        // rows=2, grid_top=10, ch=5, height=40: band1=[10,15), band2=[15,20).
        let partial = damage_rects(&[false, true, true, false], false, 2, 10, 5, 20, 40);
        assert_eq!(partial, vec![(0, 10, 20, 10)]);
    }

    #[test]
    fn span_bands_maps_the_indicator_pixels_to_its_bands() {
        // rows=2, grid_top=10, ch=5, height=40: band0=[0,10), band1=[10,15),
        // band2=[15,20), band3=[20,40).
        assert_eq!(span_bands(0, 4, 2, 10, 5, 40), Some((0, 0)));
        assert_eq!(span_bands(12, 22, 2, 10, 5, 40), Some((1, 3)));
        assert_eq!(span_bands(5, 5, 2, 10, 5, 40), None);
    }

    #[test]
    fn swar_blend_over_premul_matches_exact_integer_division() {
        let fg = Rgb::new(213, 127, 42);
        for cov in [0u8, 1, 17, 64, 127, 128, 200, 254, 255] {
            for a_d in [0u32, 64, 191, 255] {
                for (r_d, g_d, b_d) in [(0u32, 0u32, 0u32), (30, 60, 90), (200, 150, 100), (255, 255, 255)] {
                    let dst = (a_d << 24) | (r_d << 16) | (g_d << 8) | b_d;
                    let got = blend_over_premul(dst, fg, cov);
                    let expected = if cov == 0 {
                        dst
                    } else if cov == 255 {
                        0xFF00_0000 | ((fg.r as u32) << 16) | ((fg.g as u32) << 8) | (fg.b as u32)
                    } else {
                        let a_s = cov as u32;
                        let inv = 255 - a_s;
                        let out_a = (a_s + (a_d * inv + 127) / 255).min(255);
                        let out_r = ((fg.r as u32 * a_s + r_d * inv + 127) / 255).min(255);
                        let out_g = ((fg.g as u32 * a_s + g_d * inv + 127) / 255).min(255);
                        let out_b = ((fg.b as u32 * a_s + b_d * inv + 127) / 255).min(255);
                        (out_a << 24) | (out_r << 16) | (out_g << 8) | out_b
                    };
                    assert_eq!(got, expected, "cov={cov} dst={dst:#010x}");
                }
            }
        }
    }

    #[test]
    fn unchanged_frame_returns_empty_damage_and_skips_repaint() {
        let (config, mut fonts, mut term, windows) = setup(20, 6);
        let (w, h) = canvas(&term, &fonts, &config);
        let bar = windows.bar_row(term.cols);
        let mut carry = vec![false; term.rows + 2];
        let mut buf = vec![0u32; w * h];

        term.mark_all_dirty();
        let r1 = render_terminal(
            &mut buf, w, h, &mut term, &mut fonts, &config, true, None, &bar,
            FrameDamage { bar_rebuilt: true, carry: &mut carry },
        );
        assert!(!r1.is_empty());
        // Second frame drains carried bands into the alternate buffer.
        let r2 = render_terminal(
            &mut buf, w, h, &mut term, &mut fonts, &config, true, None, &bar,
            FrameDamage { bar_rebuilt: false, carry: &mut carry },
        );
        assert!(!r2.is_empty());
        // Third frame with no changes returns empty damage and touches nothing.
        let before = buf.clone();
        let r3 = render_terminal(
            &mut buf, w, h, &mut term, &mut fonts, &config, true, None, &bar,
            FrameDamage { bar_rebuilt: false, carry: &mut carry },
        );
        assert!(r3.is_empty(), "idle frame must return empty damage rects");
        assert_eq!(buf, before);
    }

    #[test]
    fn partial_repaint_with_visible_inline_image_stays_partial_and_matches_full() {
        let (config, mut fonts, mut term, windows) = setup(30, 8);
        let cw = fonts.cell_width;
        let ch = fonts.cell_height;
        let (w, h) = canvas(&term, &fonts, &config);
        term.set_pixel_metrics(cw, ch, term.cols * cw, term.rows * ch);
        // Place a 4x4 translucent Kitty image anchored at row 0..3.
        let rgba = vec![200u8, 80, 120, 180].repeat(16);
        let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &rgba);
        let seq = format!("\x1b_Ga=T,f=32,s=4,v=4,c=4,r=3,i=1,q=2;{b64}\x1b\\");
        term.process_bytes(seq.as_bytes());
        term.process_bytes(b"\x1b[7;1Hprompt> ");

        let bar = windows.bar_row(term.cols);
        let mut carry = vec![false; term.rows + 2];
        let mut buf = vec![0u32; w * h];
        term.mark_all_dirty();
        render(&mut buf, w, h, &mut term, &mut fonts, &config, &bar, &mut carry, true);
        carry.fill(false);

        // Typing on row 6 (below the image on rows 0..3) must take the partial path!
        term.process_bytes(b"ls");
        let rects = render_terminal(
            &mut buf, w, h, &mut term, &mut fonts, &config, true, None, &bar,
            FrameDamage { bar_rebuilt: false, carry: &mut carry },
        );
        assert_eq!(rects.len(), 1);
        assert!(rects[0].3 < h as i32, "must not force a full repaint when typing below an image");

        // Compare against a full repaint reference: must be byte-identical.
        let mut reference = vec![0u32; w * h];
        let mut ref_carry = vec![false; term.rows + 2];
        term.mark_all_dirty();
        render(&mut reference, w, h, &mut term, &mut fonts, &config, &bar, &mut ref_carry, true);
        assert_eq!(buf, reference, "partial repaint below inline image must match full repaint");

        // Now dirty row 1 (overlapping the image!) and verify byte-identical compositing.
        carry.fill(false);
        term.process_bytes(b"\x1b[2;1Hoverlap");
        let rects2 = render_terminal(
            &mut buf, w, h, &mut term, &mut fonts, &config, true, None, &bar,
            FrameDamage { bar_rebuilt: false, carry: &mut carry },
        );
        assert!(rects2.iter().map(|r| r.3).sum::<i32>() < h as i32);
        term.mark_all_dirty();
        render(&mut reference, w, h, &mut term, &mut fonts, &config, &bar, &mut ref_carry, true);
        assert_eq!(buf, reference, "partial repaint overlapping inline image must match full repaint");
    }
}
