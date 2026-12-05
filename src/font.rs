//! Ultra-lightweight, lazy font loader & glyph rasterization cache using `ab_glyph` + `memmap2`.
//! Unlike eager rasterizers, `ab_glyph` does ZERO upfront glyph tessellation and mmaps font files,
//! keeping RAM usage minimal (~10-15 MB total RSS even with huge Nerd Fonts).

use std::collections::HashMap;
use std::fs::File;
use std::path::PathBuf;
use std::process::Command;

use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
use memmap2::Mmap;

use crate::config::MAX_LINE_TRIM;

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
    /// The one `PxScale` every path uses (S4): the integer cell metrics, the glyph
    /// rasterization and the baseline are all derived from this single value, so a
    /// glyph can never be rasterized at a size that disagrees with its cell. It is
    /// produced only by [`resolve_scale`] and shared by every font face, which keeps
    /// bold/italic/fallback glyphs in the same em as the primary face.
    scale: PxScale,
    pub cell_width: usize,
    pub cell_height: usize,
    pub baseline: i32,
    /// Pixels of the cell's leading removed from the top (S3). `0` reproduces the
    /// metrics this atlas computed before the key existed.
    pub line_trim: usize,
    cache: HashMap<(char, FontStyle), CachedGlyph>,
}

impl FontAtlas {
    pub fn load(family: &str, font_size: f32, line_trim: usize) -> Result<Self, String> {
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

        let scale = resolve_scale(&regular.as_ref(), font_size);
        let line_trim = line_trim.min(MAX_LINE_TRIM as usize);
        let (cell_width, cell_height, baseline) =
            compute_cell_metrics(&regular.as_ref(), scale, line_trim);

        Ok(Self {
            regular,
            bold,
            italic,
            fallback,
            font_size,
            scale,
            cell_width,
            cell_height,
            baseline,
            line_trim,
            cache: HashMap::with_capacity(128),
        })
    }

    /// Change font size live (Ctrl++ / Ctrl+- / Ctrl+0) and clear raster cache.
    pub fn set_size(&mut self, new_size: f32) {
        let Some(size) = font_size_change(self.font_size, new_size) else {
            return;
        };
        self.font_size = size;
        self.scale = resolve_scale(&self.regular.as_ref(), size);
        let (cw, ch, bl) = compute_cell_metrics(&self.regular.as_ref(), self.scale, self.line_trim);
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
        // Same scale as the cell metrics (S4); see `FontAtlas::scale`.
        let scale = self.scale;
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
fn em_px(pt: f32) -> f32 {
    pt * (96.0 / 72.0)
}

/// The `PxScale` a font must be scaled by so that `size_pt` really is `size_pt`.
///
/// `ab_glyph`'s `PxScale` is the pixel *text height* (ascent - descent), not an em
/// (`scale.rs:5-17`), which is why a hand-rolled `pt * 96/72` fed straight into
/// `PxScale` shrinks text by `units_per_em / height_unscaled`: 13 pt rendered at an
/// em of ~13.1 px (cell 8 x 18 px) instead of 17.33 px. `Font::pt_to_px_scale`
/// (`font.rs:73-78`) performs the em -> text-height conversion from the font's own
/// metrics. The scale is uniform (`x == y`), so the glyph advances stay proportional
/// to the cell width.
fn resolve_scale(font: &FontRef<'_>, size_pt: f32) -> PxScale {
    fallback_aware_scale(size_pt, font.pt_to_px_scale(size_pt))
}

/// Pure core of [`resolve_scale`], so the no-`units_per_em` path is testable.
///
/// A font that reports no usable `units_per_em` (or a degenerate, zero/non-finite
/// text height) cannot be em-scaled without panicking or rendering nothing, so the
/// em size itself becomes the text height, clamped to the supported font-size range
/// like every other request. Metrics stay self-consistent, just not typographically
/// exact, which is the pre-existing behaviour for such fonts.
fn fallback_aware_scale(size_pt: f32, resolved: Option<PxScale>) -> PxScale {
    match resolved {
        Some(scale) if scale.y.is_finite() && scale.y > 0.0 => scale,
        _ => PxScale::from(em_px(clamp_font_size(size_pt))),
    }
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

fn compute_cell_metrics(
    font: &FontRef<'_>,
    scale: PxScale,
    line_trim: usize,
) -> (usize, usize, i32) {
    let scaled = font.as_scaled(scale);
    let cell_width = (scaled.h_advance(font.glyph_id('M')).ceil() as usize).max(4);
    let ascent = scaled.ascent().ceil() as i32;
    let descent = (-scaled.descent()).ceil() as i32;
    let line_gap = scaled.line_gap().ceil().max(0.0) as i32;
    trimmed_cell_metrics(cell_width, ascent, descent, line_gap, line_trim)
}

/// The documented floor for a cell height in pixels (S4), unchanged by the trim.
const MIN_CELL_HEIGHT: usize = 8;

/// Pure core of [`compute_cell_metrics`]: the trim arithmetic on already-rounded font
/// metrics, so it is testable against known metric pairs without loading a font.
///
/// `line_trim` raises the text inside its cell by that many pixels (S3): the baseline
/// moves up by exactly the trim and the cell shrinks by exactly the trim, which keeps
/// every row aligned on the same grid. `line_trim = 0` reproduces the pre-trim metrics
/// byte for byte, and the trim never takes the cell below [`MIN_CELL_HEIGHT`] or below
/// the glyph ink height `ascent + descent - trim` (S4). The renderer clips only at the
/// viewport, so descenders are still drawn when the baseline rises. Values above
/// [`MAX_LINE_TRIM`] are clamped here as well, so a caller cannot bypass the config
/// range.
fn trimmed_cell_metrics(
    cell_width: usize,
    ascent: i32,
    descent: i32,
    line_gap: i32,
    line_trim: usize,
) -> (usize, usize, i32) {
    let trim = line_trim.min(MAX_LINE_TRIM as usize) as i32;
    // `line_gap >= 0`, so `ascent + descent + line_gap - trim >= ascent + descent - trim`:
    // whenever the floor wins it is already at or above the ink height.
    let height = (ascent + descent + line_gap - trim).max(MIN_CELL_HEIGHT as i32) as usize;
    let baseline = ascent + (line_gap / 2) - trim;
    (cell_width, height, baseline)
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
    fn em_px_is_the_96_dpi_em() {
        // Still the documented fallback for fonts with no `units_per_em`.
        assert!((em_px(12.0) - 16.0).abs() < 1e-6);
        assert!((em_px(9.0) - 12.0).abs() < 1e-6);
        assert!(em_px(0.0).abs() < 1e-6);
    }

    // --- S2/S3: a font-size is a typographic point size (em = pt * 96/72) ---

    /// A real font file resolved through `fc-match`, so the metrics tests exercise
    /// the same loader the terminal uses instead of a hand-built stub.
    fn test_font_bytes() -> (Vec<u8>, PathBuf) {
        let path = resolve_font_path("monospace", "regular")
            .expect("fc-match could not resolve any monospace font");
        let bytes = std::fs::read(&path).expect("resolved font file is readable");
        (bytes, path)
    }

    #[test]
    fn cell_metrics_follow_the_em_size() {
        let (bytes, _) = test_font_bytes();
        let font = FontRef::try_from_slice(&bytes).expect("font parses");
        let upem = font.units_per_em().expect("a real font declares units_per_em");
        let em = 13.0 * 96.0 / 72.0;
        let expected = (font.h_advance_unscaled(font.glyph_id('M')) / upem * em).ceil() as usize;
        let (cell_width, _, _) = compute_cell_metrics(&font, resolve_scale(&font, 13.0), 0);
        assert_eq!(cell_width, expected.max(4));
    }

    /// S3: `PxScale` is a text height, so the em-equivalent scale for a font is
    /// `em * height_unscaled / units_per_em`, which is exactly what the library's
    /// `pt_to_px_scale` returns.
    #[test]
    fn resolved_scale_is_em_equivalent() {
        let (bytes, _) = test_font_bytes();
        let font = FontRef::try_from_slice(&bytes).expect("font parses");
        let upem = font.units_per_em().expect("a real font declares units_per_em");
        let height = font.height_unscaled();
        for pt in [6.0f32, 9.0, 13.0, 26.0] {
            let scale = resolve_scale(&font, pt);
            let em = pt * 96.0 / 72.0;
            assert!(
                (scale.y * upem / height - em).abs() < 1e-3,
                "{pt} pt must scale to an em of {em} px, got {scale:?}"
            );
            assert!((scale.x - scale.y).abs() < 1e-3, "uniform scale expected");
            // The scaled font reports the same em for the font's own ascent.
            let scaled = font.as_scaled(scale);
            assert!(scaled.ascent() > 0.0);
            assert!(
                (scaled.ascent() * upem / font.ascent_unscaled() - em).abs() < 1e-2,
                "scaled ascent must be the same em"
            );
        }
    }

    /// S3: a font with no usable `units_per_em` must not panic and must keep the
    /// documented em-size fallback instead of silently rendering nothing.
    #[test]
    fn font_without_units_per_em_falls_back_to_the_em_size() {
        assert_eq!(fallback_aware_scale(13.0, None), PxScale::from(em_px(13.0)));
        // A degenerate resolution (zero or non-finite text height) is unusable too.
        assert_eq!(
            fallback_aware_scale(13.0, Some(PxScale::from(0.0))),
            PxScale::from(em_px(13.0))
        );
        assert_eq!(
            fallback_aware_scale(13.0, Some(PxScale::from(f32::NAN))),
            PxScale::from(em_px(13.0))
        );
        // A usable resolution is passed through untouched.
        let resolved = PxScale::from(22.88);
        assert_eq!(fallback_aware_scale(13.0, Some(resolved)), resolved);
    }

    /// S5: scaling stays linear, with and without a font to measure.
    #[test]
    fn doubling_the_point_size_doubles_the_scale() {
        let (bytes, _) = test_font_bytes();
        let font = FontRef::try_from_slice(&bytes).expect("font parses");
        let one = resolve_scale(&font, 13.0);
        let two = resolve_scale(&font, 26.0);
        assert!((two.y / one.y - 2.0).abs() < 1e-3, "{} vs {}", one.y, two.y);
        assert!((two.x / one.x - 2.0).abs() < 1e-3);
        // The fontless fallback path is linear too.
        assert!((em_px(26.0) / em_px(13.0) - 2.0).abs() < 1e-3);
    }

    /// S4 (structural): the atlas holds exactly one `PxScale`; cell metrics and glyph
    /// rasterization both read it, so they cannot drift apart again.
    #[test]
    fn metrics_and_rasterizer_share_one_scale() {
        let mut atlas = FontAtlas::load("monospace", 13.0, 0).expect("monospace font loads");
        let expected = {
            let font = atlas.regular.as_ref();
            resolve_scale(&font, 13.0)
        };
        assert_eq!(atlas.scale, expected, "the atlas scale comes from resolve_scale");
        let metrics = {
            let font = atlas.regular.as_ref();
            compute_cell_metrics(&font, atlas.scale, atlas.line_trim)
        };
        assert_eq!(
            (atlas.cell_width, atlas.cell_height, atlas.baseline),
            metrics,
            "cell metrics use the stored scale"
        );
        let bounds = {
            let font = atlas.regular.as_ref();
            let scaled = font.as_scaled(atlas.scale);
            let glyph = font
                .glyph_id('M')
                .with_scale_and_position(atlas.scale, ab_glyph::point(0.0, 0.0));
            scaled.outline_glyph(glyph).map(|o| o.px_bounds())
        }
        .expect("'M' has an outline");
        let glyph = atlas.get_glyph('M', FontStyle::Regular);
        assert_eq!(
            (glyph.metrics.width, glyph.metrics.height),
            (
                bounds.width().ceil().max(0.0) as usize,
                bounds.height().ceil().max(0.0) as usize
            ),
            "the rasterizer must use the same scale as the cell metrics"
        );
    }

    // --- S3/S4: `line-trim` raises the text and shrinks the cell by the same amount ---

    /// The S2 measurement as a known metric pair: ascent 14, descent 4, line gap 3 gives
    /// today's 21 px cell with the baseline at 15 (14 + 3/2), i.e. 8 px of dead space
    /// above the first ink. Ten percent of 21 px is the 2 px the user asked for (S1).
    const KNOWN: (i32, i32, i32) = (14, 4, 3);

    #[test]
    fn line_trim_zero_reproduces_todays_metrics() {
        let (ascent, descent, line_gap) = KNOWN;
        let (w, h, bl) = trimmed_cell_metrics(11, ascent, descent, line_gap, 0);
        // The pre-trim formula, written out independently so a silent drift in
        // `trimmed_cell_metrics` cannot pass this test.
        let expected_h = ((ascent + descent + line_gap) as usize).max(8);
        let expected_bl = ascent + (line_gap / 2);
        assert_eq!((w, h, bl), (11, expected_h, expected_bl));
        assert_eq!((h, bl), (21, 15), "the default rendering must stay byte-identical");
    }

    #[test]
    fn line_trim_moves_the_baseline_up_and_shrinks_the_cell_by_itself() {
        let (ascent, descent, line_gap) = KNOWN;
        let (_, plain_h, plain_bl) = trimmed_cell_metrics(11, ascent, descent, line_gap, 0);
        let (w, h, bl) = trimmed_cell_metrics(11, ascent, descent, line_gap, 2);
        assert_eq!(h, plain_h - 2, "the cell shrinks by exactly the trim");
        assert_eq!(bl, plain_bl - 2, "the baseline rises by exactly the trim");
        assert_eq!(w, 11, "the trim is vertical only");
        // The visible consequence (S3): the same text area gains rows. 210 px of
        // height fits 10 rows at 21 px and 11 rows at 19 px.
        assert_eq!((210 / plain_h, 210 / h), (10, 11));
    }

    #[test]
    fn the_cell_never_shrinks_below_the_floor_or_the_ink_height() {
        let (ascent, descent, line_gap) = (12, 3, 1); // 16 px cell, 15 px of ink
        let (_, plain_h, plain_bl) = trimmed_cell_metrics(9, ascent, descent, line_gap, 0);
        assert_eq!(plain_h, 16);
        // trim 8 on a 16 px cell asks for exactly the floor.
        let (_, h8, bl8) = trimmed_cell_metrics(9, ascent, descent, line_gap, 8);
        assert_eq!(h8, MIN_CELL_HEIGHT);
        assert_eq!(bl8, plain_bl - 8);
        // Every reachable trim keeps the documented floor and the ink height (S4).
        for trim in 0..=MAX_LINE_TRIM as usize {
            let (_, h, _) = trimmed_cell_metrics(9, ascent, descent, line_gap, trim);
            assert!(h >= MIN_CELL_HEIGHT, "trim {trim} gave {h}, below the floor");
            assert!(
                h as i32 >= ascent + descent - trim as i32,
                "trim {trim} cut into the ink height with a {h} px cell"
            );
        }
        // Values beyond the clamp cannot escape it either.
        let (_, huge, huge_bl) = trimmed_cell_metrics(9, ascent, descent, line_gap, usize::MAX);
        assert_eq!(huge, MIN_CELL_HEIGHT);
        assert_eq!(huge_bl, plain_bl - MAX_LINE_TRIM as i32);
    }

    /// S5: `main.rs` publishes exactly `fonts.cell_height` / `fonts.cell_width` through
    /// `set_pixel_metrics` and the renderer places glyphs at `fonts.baseline`, so pinning
    /// these three integers pins everything that consumes the cell height.
    #[test]
    fn atlas_publishes_the_trimmed_metrics_to_the_terminal() {
        let (bytes, _) = test_font_bytes();
        let font = FontRef::try_from_slice(&bytes).expect("font parses");
        let scale = resolve_scale(&font, 13.0);
        let expected = compute_cell_metrics(&font, scale, 2);
        let atlas = FontAtlas::load("monospace", 13.0, 2).expect("monospace font loads");
        assert_eq!(atlas.line_trim, 2);
        assert_eq!(
            (atlas.cell_width, atlas.cell_height, atlas.baseline),
            expected,
            "the published pixel metrics must be the trimmed ones"
        );
        let plain = FontAtlas::load("monospace", 13.0, 0).expect("monospace font loads");
        assert_eq!(atlas.cell_height, plain.cell_height - 2);
        assert_eq!(atlas.baseline, plain.baseline - 2);
    }

    /// Reload/zoom path: re-rasterizing for a new size must not reset the trim.
    #[test]
    fn a_size_change_keeps_the_trim() {
        let mut atlas = FontAtlas::load("monospace", 13.0, 2).expect("monospace font loads");
        atlas.set_size(26.0);
        let expected = {
            let font = atlas.regular.as_ref();
            compute_cell_metrics(&font, atlas.scale, 2)
        };
        assert_eq!(atlas.line_trim, 2, "re-rasterizing must not reset the trim");
        assert_eq!(
            (atlas.cell_width, atlas.cell_height, atlas.baseline),
            expected
        );
    }

    /// S5 measurement, without opening a window:
    /// `cargo test cell_metrics_report_for_13_and_26_pt -- --nocapture`.
    #[test]
    fn cell_metrics_report_for_13_and_26_pt() {
        let jetbrains = resolve_font_path("JetBrainsMono Nerd Font Mono", "regular")
            .filter(|p| p.to_string_lossy().contains("JetBrains"))
            .or_else(|| {
                resolve_font_path("JetBrains Mono", "regular")
                    .filter(|p| p.to_string_lossy().contains("JetBrains"))
            });
        let (bytes, used) = match jetbrains {
            Some(path) => (std::fs::read(&path).expect("font file is readable"), path),
            None => test_font_bytes(),
        };
        let font = FontRef::try_from_slice(&bytes).expect("font parses");
        let mut measured = Vec::new();
        for pt in [13.0f32, 26.0] {
            let (cell_width, cell_height, _) =
                compute_cell_metrics(&font, resolve_scale(&font, pt), 0);
            let cols = 1680 / cell_width;
            println!(
                "{} at {pt} pt: cell {cell_width} x {cell_height} px, {cols} columns across 1680 px",
                used.display()
            );
            measured.push((cell_width, cell_height, cols));
        }
        let (w13, h13, cols13) = measured[0];
        let (w26, h26, _) = measured[1];
        assert!(w26 + 2 >= 2 * w13 && w26 <= 2 * w13, "cell width stays linear");
        assert!(h26 + 2 >= 2 * h13 && h26 <= 2 * h13, "cell height stays linear");
        // The specific numbers belong to JetBrains Mono (units_per_em 1000, ascender
        // 1020, descender -300, advance 600), so they are only pinned for that font.
        if used.to_string_lossy().contains("JetBrains") {
            assert!((10..=12).contains(&w13), "13 pt cell width ~11 px, got {w13}");
            assert!((22..=25).contains(&h13), "13 pt cell height ~23 px, got {h13}");
            assert!((148..=156).contains(&cols13), "~152 columns, got {cols13}");
        }
    }
}
