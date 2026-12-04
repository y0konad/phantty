//! Ultra-lightweight, lazy font loader & glyph rasterization cache using `ab_glyph` + `memmap2`.
//! Unlike eager rasterizers, `ab_glyph` does ZERO upfront glyph tessellation and mmaps font files,
//! keeping RAM usage minimal (~10-15 MB total RSS even with huge Nerd Fonts).

use std::collections::HashMap;
use std::fs::File;
use std::path::PathBuf;
use std::process::Command;

use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
use memmap2::Mmap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FontStyle {
    Regular,
    Bold,
    Italic,
}

#[derive(Debug, Clone, Copy)]
pub struct GlyphMetrics {
    pub width: usize,
    pub height: usize,
    pub xmin: i32,
    pub y_offset: i32,
}

#[derive(Debug, Clone)]
pub struct CachedGlyph {
    pub metrics: GlyphMetrics,
    pub bitmap: Vec<u8>,
}

/// Memory-mapped font file. Parsing a `FontRef` from the mmap slice is O(1) and zero-allocation.
struct MappedFont {
    _mmap: Mmap,
}

impl MappedFont {
    fn open(path: &PathBuf) -> Result<Self, String> {
        let file = File::open(path)
            .map_err(|e| format!("Failed to open font {}: {}", path.display(), e))?;
        let mmap = unsafe { Mmap::map(&file) }
            .map_err(|e| format!("Failed to mmap font {}: {}", path.display(), e))?;
        // Validate header once
        FontRef::try_from_slice(&mmap)
            .map_err(|e| format!("Failed to parse font {}: {:?}", path.display(), e))?;
        Ok(Self { _mmap: mmap })
    }

    #[inline]
    fn as_ref(&self) -> FontRef<'_> {
        FontRef::try_from_slice(&self._mmap).unwrap()
    }
}

pub struct FontAtlas {
    regular: MappedFont,
    bold: Option<MappedFont>,
    italic: Option<MappedFont>,
    fallback: Option<MappedFont>,
    pub font_size: f32,
    pub cell_width: usize,
    pub cell_height: usize,
    pub baseline: i32,
    cache: HashMap<(char, FontStyle), CachedGlyph>,
}

impl FontAtlas {
    pub fn load(family: &str, font_size: f32) -> Result<Self, String> {
        let regular_path = resolve_font_path(family, "regular")
            .or_else(|| resolve_font_path("monospace", "regular"))
            .ok_or_else(|| format!("No monospace font found for family '{}'", family))?;

        let regular = MappedFont::open(&regular_path)?;

        let bold = resolve_font_path(family, "bold")
            .filter(|p| p != &regular_path)
            .and_then(|p| MappedFont::open(&p).ok());

        let italic = resolve_font_path(family, "italic")
            .filter(|p| p != &regular_path)
            .and_then(|p| MappedFont::open(&p).ok());

        let fallback = resolve_font_path("DejaVu Sans Mono", "regular")
            .filter(|p| p != &regular_path)
            .and_then(|p| MappedFont::open(&p).ok());

        let (cell_width, cell_height, baseline) = compute_cell_metrics(&regular.as_ref(), font_size);

        Ok(Self {
            regular,
            bold,
            italic,
            fallback,
            font_size,
            cell_width,
            cell_height,
            baseline,
            cache: HashMap::with_capacity(128),
        })
    }

    /// Change font size live (Ctrl++ / Ctrl+- / Ctrl+0) and clear raster cache.
    pub fn set_size(&mut self, new_size: f32) {
        let Some(size) = font_size_change(self.font_size, new_size) else {
            return;
        };
        self.font_size = size;
        let (cw, ch, bl) = compute_cell_metrics(&self.regular.as_ref(), size);
        self.cell_width = cw;
        self.cell_height = ch;
        self.baseline = bl;
        self.cache.clear();
    }

    /// Fetch or lazily rasterize a glyph (bounded cache so RAM stays flat).
    pub fn get_glyph(&mut self, c: char, style: FontStyle) -> &CachedGlyph {
        if self.cache.len() > 2048 {
            self.cache.clear();
        }

        let key = (c, style);
        if !self.cache.contains_key(&key) {
            let glyph = self.rasterize_glyph(c, style);
            self.cache.insert(key, glyph);
        }
        self.cache.get(&key).unwrap()
    }

    fn rasterize_glyph(&self, c: char, style: FontStyle) -> CachedGlyph {
        let font = self.select_font(c, style);
        let scale = PxScale::from(pt_to_px(self.font_size));
        let scaled = font.as_scaled(scale);
        let glyph_id = font.glyph_id(c);
        let glyph = glyph_id.with_scale_and_position(scale, ab_glyph::point(0.0, 0.0));

        if let Some(outlined) = scaled.outline_glyph(glyph) {
            let bounds = outlined.px_bounds();
            let width = bounds.width().ceil().max(0.0) as usize;
            let height = bounds.height().ceil().max(0.0) as usize;
            let mut bitmap = vec![0u8; width * height];
            outlined.draw(|x, y, v| {
                let ux = x as usize;
                let uy = y as usize;
                if ux < width && uy < height {
                    bitmap[uy * width + ux] = (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                }
            });
            let xmin = bounds.min.x.floor() as i32;
            let y_offset = bounds.min.y.floor() as i32;
            CachedGlyph {
                metrics: GlyphMetrics {
                    width,
                    height,
                    xmin,
                    y_offset,
                },
                bitmap,
            }
        } else {
            CachedGlyph {
                metrics: GlyphMetrics {
                    width: 0,
                    height: 0,
                    xmin: 0,
                    y_offset: 0,
                },
                bitmap: Vec::new(),
            }
        }
    }

    fn select_font(&self, c: char, style: FontStyle) -> FontRef<'_> {
        let primary = match style {
            FontStyle::Bold => self.bold.as_ref().unwrap_or(&self.regular),
            FontStyle::Italic => self.italic.as_ref().unwrap_or(&self.regular),
            FontStyle::Regular => &self.regular,
        };
        let p_ref = primary.as_ref();
        if p_ref.glyph_id(c).0 != 0 {
            return p_ref;
        }
        let r_ref = self.regular.as_ref();
        if r_ref.glyph_id(c).0 != 0 {
            return r_ref;
        }
        if let Some(ref fb) = self.fallback {
            let f_ref = fb.as_ref();
            if f_ref.glyph_id(c).0 != 0 {
                return f_ref;
            }
        }
        p_ref
    }
}

#[inline]
fn pt_to_px(pt: f32) -> f32 {
    pt * (96.0 / 72.0)
}

const MIN_FONT_SIZE: f32 = 6.0;
const MAX_FONT_SIZE: f32 = 72.0;

/// Resolve a requested physical font size into the supported range.
fn clamp_font_size(requested: f32) -> f32 {
    requested.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE)
}

/// The physical size a reload must apply to `current`, or `None` when nothing changes.
///
/// Any real difference re-rasterizes, because a sub-pixel tolerance would keep the
/// cell metrics measured at the previous scale factor (S7).
fn font_size_change(current: f32, requested: f32) -> Option<f32> {
    let clamped = clamp_font_size(requested);
    if !clamped.is_finite() || clamped == current {
        return None;
    }
    Some(clamped)
}

fn compute_cell_metrics(font: &FontRef<'_>, size_pt: f32) -> (usize, usize, i32) {
    let scaled = font.as_scaled(PxScale::from(pt_to_px(size_pt)));
    let cell_width = (scaled.h_advance(font.glyph_id('M')).ceil() as usize).max(4);
    let ascent = scaled.ascent().ceil() as i32;
    let descent = (-scaled.descent()).ceil() as i32;
    let line_gap = scaled.line_gap().ceil().max(0.0) as i32;
    let cell_height = ((ascent + descent + line_gap) as usize).max(8);
    let baseline = ascent + (line_gap / 2);
    (cell_width, cell_height, baseline)
}

fn resolve_font_path(family: &str, style: &str) -> Option<PathBuf> {
    let query = format!("{}:style={}", family, style);
    let out = Command::new("fc-match")
        .args(["--format=%{file}", &query])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let path_str = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if path_str.is_empty() {
        None
    } else {
        let p = PathBuf::from(path_str);
        if p.exists() {
            Some(p)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- S7: a physical size change always re-rasterizes ---

    #[test]
    fn font_size_change_reloads_on_any_physical_difference() {
        // A sub-pixel difference still yields new cell metrics at another scale factor.
        assert_eq!(font_size_change(16.0, 16.05), Some(16.05));
        assert_eq!(font_size_change(16.0, 15.95), Some(15.95));
        // An identical size is a no-op.
        assert_eq!(font_size_change(16.0, 16.0), None);
        // The supported range still clamps.
        assert_eq!(font_size_change(16.0, 100.0), Some(MAX_FONT_SIZE));
        assert_eq!(font_size_change(16.0, 1.0), Some(MIN_FONT_SIZE));
        // Garbage never reaches the rasterizer.
        assert_eq!(font_size_change(16.0, f32::NAN), None);
    }

    #[test]
    fn pt_to_px_uses_96_dpi() {
        assert!((pt_to_px(12.0) - 16.0).abs() < 1e-6);
        assert!((pt_to_px(9.0) - 12.0).abs() < 1e-6);
        assert!(pt_to_px(0.0).abs() < 1e-6);
    }
}
