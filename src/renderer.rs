//! Ultra-fast, zero-GPU-bloat CPU framebuffer renderer for `softbuffer`.
//! Uses integer alpha blending and pre-rasterized glyphs for <1ms frames and minimal RSS.

use crate::config::Config;
use crate::font::{FontAtlas, FontStyle};
use crate::term::cell::{resolve_color, CellFlags, Rgb};
use crate::term::{CursorStyle, Terminal};

/// Fast integer alpha blend of `fg` over `bg` using 8-bit coverage `alpha` (0..=255).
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

/// Render the terminal viewport into the softbuffer pixel slice (`0x00RRGGBB`).
pub fn render_terminal(
    buf: &mut [u32],
    width: usize,
    height: usize,
    term: &mut Terminal,
    fonts: &mut FontAtlas,
    config: &Config,
    focused: bool,
) {
    if width == 0 || height == 0 || buf.len() < width * height {
        return;
    }

    let bg_u32 = config.background.to_u32();
    // Always fill background cleanly (a single memset of ~2MB takes ~0.15ms on modern CPUs
    // and guarantees zero artifacts on resize, Wayland buffer swaps, or padding areas).
    buf[..width * height].fill(bg_u32);

    let pad_x = config.window_padding_x as usize;
    let pad_y = config.window_padding_y as usize;
    let cw = fonts.cell_width;
    let ch = fonts.cell_height;
    let baseline = fonts.baseline;

    let cursor_visible = term.cursor.visible && term.display_offset == 0;
    let cursor_row = term.cursor.row;
    let cursor_col = term.cursor.col;
    let cursor_style = term.cursor.style;

    for row_idx in 0..term.rows {
        let py = pad_y + row_idx * ch;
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
            if is_cursor_cell && cursor_style == CursorStyle::Block && focused {
                bg = config.cursor_color;
                fg = config.background;
            }

            // Draw cell background if different from window background
            if bg != config.background {
                fill_rect(buf, width, height, px, py, draw_w, ch, bg.to_u32());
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
                            buf[row_off + dst_x as usize] = blend(bg, fg, cov);
                        }
                    }
                }
            }

            // Underline
            if cell.flags.contains(CellFlags::UNDERLINE) {
                let uy = (py + ch.saturating_sub(2)).min(height - 1);
                fill_rect(buf, width, height, px, uy, draw_w, 1, fg.to_u32());
            }

            // Strikethrough
            if cell.flags.contains(CellFlags::STRIKETHROUGH) {
                let sy = (py + ch / 2).min(height - 1);
                fill_rect(buf, width, height, px, sy, draw_w, 1, fg.to_u32());
            }

            // Cursor overlays (bar, underline, or hollow block when unfocused)
            if is_cursor_cell {
                let cur_u32 = config.cursor_color.to_u32();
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
            config.selection_bg.to_u32(),
        );
    }

    // Clear dirty flags
    for row in &mut term.grid {
        row.dirty = false;
    }
    term.full_redraw = false;
}
