//! Ultra-fast, zero-GPU-bloat CPU framebuffer renderer for `softbuffer`.
//! Uses integer alpha blending and pre-rasterized glyphs for <1ms frames and minimal RSS.

use crate::config::Config;
use crate::font::{FontAtlas, FontStyle};
use crate::term::cell::{resolve_color, CellFlags, Rgb};
use crate::term::{CursorStyle, DecodedImage, ImagePlacement, Terminal, MAX_IMAGE_PIXELS};
use crate::windows::BarRow;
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
    let r = (c.r as u32 * a + 127) / 255;
    let g = (c.g as u32 * a + 127) / 255;
    let b = (c.b as u32 * a + 127) / 255;
    (a << 24) | (r << 16) | (g << 8) | b
}

/// Porter-Duff `SRC_OVER` of an opaque RGB foreground with 8-bit coverage `cov` over a
/// premultiplied ARGB8888 destination pixel. Keeps glyphs/images 100% opaque on translucent bg.
#[inline(always)]
pub fn blend_over_premul(dst: u32, fg: Rgb, cov: u8) -> u32 {
    if cov == 0 {
        return dst;
    }
    if cov == 255 {
        return 0xFF00_0000 | ((fg.r as u32) << 16) | ((fg.g as u32) << 8) | (fg.b as u32);
    }
    let a_s = cov as u32;
    let inv = 255 - a_s;
    let a_d = (dst >> 24) & 0xFF;
    let r_d = (dst >> 16) & 0xFF;
    let g_d = (dst >> 8) & 0xFF;
    let b_d = dst & 0xFF;

    let out_a = (a_s + (a_d * inv + 127) / 255).min(255);
    let out_r = ((fg.r as u32 * a_s + r_d * inv + 127) / 255).min(255);
    let out_g = ((fg.g as u32 * a_s + g_d * inv + 127) / 255).min(255);
    let out_b = ((fg.b as u32 * a_s + b_d * inv + 127) / 255).min(255);
    (out_a << 24) | (out_r << 16) | (out_g << 8) | out_b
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
/// on translucent terminal backgrounds.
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
            buf[index] = blend_over_premul(buf[index], fg, alpha);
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

    let mut slot_col = 0usize;
    let total_cols = bar.width();
    for segment in &bar.segments {
        let slot_x = pad_x + slot_col * cw;
        let slot_w = segment.width.min(total_cols.saturating_sub(slot_col)) * cw;
        let (bg, fg) = if segment.active {
            (config.selection_bg, config.selection_fg)
        } else {
            (config.background, config.foreground)
        };
        if segment.active {
            fill_rect(buf, width, height, slot_x, pad_y, slot_w, ch, premul_argb(bg, 255));
        }

        let mut col = 0usize;
        for c in segment.text.chars() {
            let cell_span = UnicodeWidthChar::width(c).unwrap_or(0);
            if cell_span == 0 {
                continue;
            }
            if col + cell_span > segment.width {
                break;
            }
            if c != ' ' {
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

/// Render the terminal viewport into the pixel slice (premultiplied ARGB8888).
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
) {
    if width == 0 || height == 0 || buf.len() < width * height {
        return;
    }

    let bg_alpha = (config.background_opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
    let bg_u32 = premul_argb(config.background, bg_alpha);
    // Always fill background cleanly (a single memset of ~2MB takes ~0.15ms on modern CPUs
    // and guarantees zero artifacts on resize, Wayland buffer swaps, or padding areas).
    buf[..width * height].fill(bg_u32);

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

    for row_idx in 0..term.rows {
        let py = grid_top + row_idx * ch;
        if py >= height {
            break;
        }

        // Snapshot row cells count without holding immutable borrow during glyph lookup
        let cols_to_draw = term.cols;

        for col_idx in 0..cols_to_draw {
            let px = pad_x + col_idx * cw;
            if px >= width {
                break;
            }

            let cell = {
                let row = term.visible_row(row_idx);
                if col_idx < row.len() {
                    row[col_idx]
                } else {
                    continue;
                }
            };

            if cell.flags.contains(CellFlags::WIDE_SPACER) {
                continue;
            }

            let cell_span = if cell.flags.contains(CellFlags::WIDE_CHAR) {
                2
            } else {
                1
            };
            let draw_w = cw * cell_span;

            let mut fg = resolve_color(cell.fg, config.foreground, config.background, &config.palette);
            let mut bg = resolve_color(cell.bg, config.foreground, config.background, &config.palette);

            if cell.flags.contains(CellFlags::DIM) {
                fg = fg.dimmed();
            }
            if cell.flags.contains(CellFlags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
            }

            let selected = term.is_selected(row_idx, col_idx);
            if selected {
                bg = config.selection_bg;
                fg = config.selection_fg;
            }

            let is_cursor_cell = cursor_visible && row_idx == cursor_row && col_idx == cursor_col;
            let is_solid_cursor =
                is_cursor_cell && cursor_style == CursorStyle::Block && focused;
            if is_solid_cursor {
                bg = config.cursor_color;
                fg = config.background;
            }

            // Draw cell background if different from window background
            if bg != config.background {
                let cell_bg_alpha = if is_solid_cursor { 255 } else { bg_alpha };
                fill_rect(
                    buf,
                    width,
                    height,
                    px,
                    py,
                    draw_w,
                    ch,
                    premul_argb(bg, cell_bg_alpha),
                );
            }

            // Draw glyph
            if cell.c != ' ' && !cell.flags.contains(CellFlags::HIDDEN) {
                let style = if cell.flags.contains(CellFlags::BOLD) {
                    FontStyle::Bold
                } else if cell.flags.contains(CellFlags::ITALIC) {
                    FontStyle::Italic
                } else {
                    FontStyle::Regular
                };

                let glyph = fonts.get_glyph(cell.c, style);
                let gm = glyph.metrics;
                if gm.width > 0 && gm.height > 0 {
                    let gx_start = px as i32 + gm.xmin;
                    let gy_start = py as i32 + baseline + gm.y_offset;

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
                            if dst_x < 0 || dst_x >= width as i32 {
                                continue;
                            }
                            let idx = row_off + dst_x as usize;
                            buf[idx] = blend_over_premul(buf[idx], fg, cov);
                        }
                    }
                }
            }

            // Underline
            if cell.flags.contains(CellFlags::UNDERLINE) {
                let uy = (py + ch.saturating_sub(2)).min(height - 1);
                fill_rect(buf, width, height, px, uy, draw_w, 1, premul_argb(fg, 255));
            }

            // Strikethrough
            if cell.flags.contains(CellFlags::STRIKETHROUGH) {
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

    // S5: inline images composite over the finished cell pass and under nothing, so text
    // drawn after the image (or by the next frame) cannot erase them within their span. The
    // anchor is an absolute line, so `image_view_top` resolves the scrollback and the scroll
    // offset: an image whose line scrolled out returns `None` and is not drawn at all.
    let image_clip = (
        pad_x,
        grid_top,
        (pad_x + term.cols.saturating_mul(cw)).min(width),
        (grid_top + term.rows.saturating_mul(ch)).min(height),
    );
    // An image only draws on the screen it was emitted on, so leaving the alternate screen
    // cannot paint an app's images over the shell's rows (and vice versa).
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
        draw_image_premul(buf, width, height, x, y, image_clip, &image.pixels);
    }

    // Subtle scrollback indicator on right edge when scrolled up
    if !term.in_alt_screen && term.display_offset > 0 && !term.scrollback.is_empty() {
        let total = term.scrollback.len() + term.rows;
        let thumb_h = ((term.rows as f32 / total as f32) * height as f32)
            .max(20.0) as usize;
        let scroll_ratio =
            1.0 - (term.display_offset as f32 / term.scrollback.len() as f32);
        let thumb_y = ((height.saturating_sub(thumb_h)) as f32 * scroll_ratio) as usize;
        let bar_w = 4usize.min(width);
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

    // The bar is cheap to blit and the buffer is fully repainted each frame, so it
    // is redrawn with the frame; only window-state changes alter its content (S1).
    draw_bar(buf, width, height, bar, fonts, config);

    // Universal top-right "COPIED" / "COPIED ALL" notification badge (above text, cursor, and inline images)
    if let Some(label) = toast {
        draw_toast(buf, width, height, fonts, label);
    }

    // Clear dirty flags
    for row in &mut term.grid {
        row.dirty = false;
    }
    term.full_redraw = false;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::{DecodedImage, ImagePlacement};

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
}
