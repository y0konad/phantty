//! Ultra-lightweight, lazy font loader & glyph rasterization cache using `ab_glyph` + `memmap2`.
//! Unlike eager rasterizers, `ab_glyph` does ZERO upfront glyph tessellation and mmaps font files,
//! keeping RAM usage minimal (~10-15 MB total RSS even with huge Nerd Fonts).

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::fs::File;
use std::sync::Arc;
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
    pub bitmap: Box<[u8]>,
    /// Monotonic use counter so the bounded cache can evict the coldest glyphs
    /// instead of clearing every entry at once.
    pub last_used: u64,
}

/// Direct-indexed printable ASCII table (`0x20..=0x7E`, 95 chars × 3 styles = 285 slots).
/// 99%+ of terminal cells hit this array in O(1) with zero hashing, zero `last_used`
/// clock writes, and zero eviction pressure on the non-ASCII HashMap.
const ASCII_FIRST: usize = 0x20;
const ASCII_COUNT: usize = 95;
const ASCII_SLOTS: usize = ASCII_COUNT * 3;

#[inline(always)]
fn ascii_slot(c: char, style: FontStyle) -> Option<usize> {
    let code = c as usize;
    if (ASCII_FIRST..ASCII_FIRST + ASCII_COUNT).contains(&code) {
        let style_off = match style {
            FontStyle::Regular => 0,
            FontStyle::Bold => ASCII_COUNT,
            FontStyle::Italic => ASCII_COUNT * 2,
        };
        Some(style_off + (code - ASCII_FIRST))
    } else {
        None
    }
}

/// Tiny multiplicative hasher for the glyph cache key.
///
/// The key is a packed `u64` built from the code point, the style and the wide
/// slot, so the default SipHash bought nothing but cost tens of nanoseconds per
/// cell on the render hot path (tens of thousands of lookups per frame).
#[derive(Default)]
struct GlyphHasher(u64);

impl Hasher for GlyphHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ b as u64).wrapping_mul(0x100_0000_01b3);
        }
    }

    #[inline]
    fn write_u64(&mut self, value: u64) {
        self.0 = value.wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

fn glyph_key(c: char, style: FontStyle, wide: bool) -> u64 {
    let style_bits = match style {
        FontStyle::Regular => 0u64,
        FontStyle::Bold => 1,
        FontStyle::Italic => 2,
    };
    (c as u64) | (style_bits << 32) | ((wide as u64) << 34)
}

/// Memory-mapped font file. Parsing a `FontRef` from the mmap slice is O(1) and zero-allocation.
/// Faces of the same file (a TTC collection, or a file matched by several queries)
/// share one `Mmap`, so the pages are mapped and faulted once instead of per face.
struct MappedFont {
    mmap: Arc<Mmap>,
    index: u32,
}

/// Map one font file and validate the requested face.
fn open_face(path: &PathBuf, index: u32) -> Result<MappedFont, String> {
    let file = File::open(path)
        .map_err(|e| format!("Failed to open font {}: {}", path.display(), e))?;
    let mmap = unsafe { Mmap::map(&file) }
        .map_err(|e| format!("Failed to mmap font {}: {}", path.display(), e))?;
    // Validate header once (supports both standalone TTF/OTF and TTC collections)
    FontRef::try_from_slice_and_index(&mmap, index)
        .map_err(|e| format!("Failed to parse font {}[{}]: {:?}", path.display(), index, e))?;
    Ok(MappedFont {
        mmap: Arc::new(mmap),
        index,
    })
}

/// Open a face, reusing the mapping already opened for the same path in this load.
fn open_shared(
    path: &PathBuf,
    index: u32,
    maps: &mut Vec<(PathBuf, Arc<Mmap>)>,
) -> Result<MappedFont, String> {
    let mmap = match maps.iter().find(|(p, _)| p == path) {
        Some((_, shared)) => Arc::clone(shared),
        None => {
            let file = File::open(path)
                .map_err(|e| format!("Failed to open font {}: {}", path.display(), e))?;
            let map = unsafe { Mmap::map(&file) }
                .map_err(|e| format!("Failed to mmap font {}: {}", path.display(), e))?;
            let shared = Arc::new(map);
            maps.push((path.clone(), Arc::clone(&shared)));
            shared
        }
    };
    // Validate header once (supports both standalone TTF/OTF and TTC collections)
    FontRef::try_from_slice_and_index(&mmap, index)
        .map_err(|e| format!("Failed to parse font {}[{}]: {:?}", path.display(), index, e))?;
    Ok(MappedFont { mmap, index })
}

/// A fallback face that is mapped and parsed on first use.
///
/// The CJK fallbacks are multi-megabyte collections whose parse faults megabytes
/// of pages; a session that never draws a CJK glyph never pays for them, in RSS
/// or in startup time. Resolution is identical to mapping them eagerly: the
/// first glyph that needs one opens it, and later lookups reuse it.
enum LazyFont {
    Pending(PathBuf, u32),
    Open(MappedFont),
    Unavailable,
}

impl LazyFont {
    fn materialize(&mut self) {
        if let LazyFont::Pending(path, index) = self {
            let (path, index) = (path.clone(), *index);
            *self = match open_face(&path, index) {
                Ok(mapped) => LazyFont::Open(mapped),
                Err(_) => LazyFont::Unavailable,
            };
        }
    }
}

impl MappedFont {
    #[inline]
    fn as_ref(&self) -> FontRef<'_> {
        FontRef::try_from_slice_and_index(&self.mmap, self.index).unwrap()
    }
}

pub struct FontAtlas {
    regular: MappedFont,
    bold: Option<MappedFont>,
    italic: Option<MappedFont>,
    fallbacks: Vec<LazyFont>,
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
    /// Flat direct-indexed cache for printable ASCII (`0x20..=0x7E` × 3 styles).
    ascii_cache: Box<[Option<CachedGlyph>]>,
    cache: HashMap<u64, CachedGlyph, BuildHasherDefault<GlyphHasher>>,
    /// Incremented on every non-ASCII glyph lookup to track recency for LRU eviction.
    clock: u64,
}

/// Soft ceiling for the glyph cache; twice this many entries triggers LRU eviction.
pub(crate) const GLYPH_CACHE_LIMIT: usize = 2048;
/// Number of coldest glyphs dropped when the cache overflows.
pub(crate) const GLYPH_CACHE_EVICT: usize = 512;

impl FontAtlas {
    pub fn load(family: &str, font_size: f32, line_trim: usize) -> Result<Self, String> {
        // Every fontconfig query runs at once: each `fc-match` is a fork+exec that
        // costs ~10 ms, so resolving them in parallel pays one query instead of
        // seven. Order is preserved, so the selection logic below is unchanged.
        let queries = [
            format!("{}:style=regular", family),
            String::from("monospace:style=regular"),
            format!("{}:style=bold", family),
            format!("{}:style=italic", family),
            String::from("DejaVu Sans Mono:style=regular"),
            String::from("Noto Sans Mono CJK JP:style=regular"),
            String::from(":lang=ja:monospace"),
            String::from("Noto Sans CJK JP:style=regular"),
        ];
        let resolved: Vec<Option<(PathBuf, u32)>> = std::thread::scope(|scope| {
            let handles: Vec<_> = queries
                .iter()
                .map(|q| scope.spawn(move || resolve_font_face(q)))
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().ok().flatten())
                .collect()
        });

        let (regular_path, regular_idx) = resolved[0]
            .clone()
            .or_else(|| resolved[1].clone())
            .ok_or_else(|| format!("No monospace font found for family '{}'", family))?;

        let mut maps: Vec<(PathBuf, Arc<Mmap>)> = Vec::new();
        let regular = open_shared(&regular_path, regular_idx, &mut maps)?;

        let bold = resolved[2]
            .clone()
            .filter(|(p, i)| p != &regular_path || *i != regular_idx)
            .and_then(|(p, i)| open_shared(&p, i, &mut maps).ok());

        let italic = resolved[3]
            .clone()
            .filter(|(p, i)| p != &regular_path || *i != regular_idx)
            .and_then(|(p, i)| open_shared(&p, i, &mut maps).ok());

        let mut seen = vec![(regular_path, regular_idx)];
        let mut fallbacks = Vec::new();
        for resolved in resolved.iter().skip(4).flatten() {
            let (p, i) = resolved.clone();
            if !seen.iter().any(|(sp, si)| sp == &p && *si == i) {
                seen.push((p.clone(), i));
                fallbacks.push(LazyFont::Pending(p, i));
            }
        }

        let scale = resolve_scale(&regular.as_ref(), font_size);
        let line_trim = line_trim.min(MAX_LINE_TRIM as usize);
        let (cell_width, cell_height, baseline) =
            compute_cell_metrics(&regular.as_ref(), scale, line_trim);

        Ok(Self {
            regular,
            bold,
            italic,
            fallbacks,
            font_size,
            scale,
            cell_width,
            cell_height,
            baseline,
            line_trim,
            ascii_cache: vec![None; ASCII_SLOTS].into_boxed_slice(),
            cache: HashMap::with_capacity_and_hasher(256, BuildHasherDefault::default()),
            clock: 0,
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
        self.ascii_cache.fill(None);
        self.cache.clear();
    }

    /// Fetch or lazily rasterize a glyph (bounded cache so RAM stays flat).
    #[inline]
    pub fn get_glyph(&mut self, c: char, style: FontStyle) -> &CachedGlyph {
        self.get_glyph_in_slot(c, style, false)
    }

    /// Fetch or lazily rasterize a glyph, allowing Nerd Font icons to expand cleanly
    /// into a two-cell slot when `wide_slot` is true (e.g., followed by a blank cell).
    #[inline]
    pub fn get_glyph_in_slot(
        &mut self,
        c: char,
        style: FontStyle,
        wide_slot: bool,
    ) -> &CachedGlyph {
        // Hot path: printable ASCII never expands as a Nerd icon and lives in a
        // direct-indexed array — one load, zero hash, zero clock mutation.
        if let Some(slot) = ascii_slot(c, style) {
            if self.ascii_cache[slot].is_none() {
                let glyph = self.rasterize_glyph(c, style, false);
                self.ascii_cache[slot] = Some(glyph);
            }
            return self.ascii_cache[slot].as_ref().unwrap();
        }
        self.get_non_ascii_glyph(c, style, wide_slot)
    }

    fn get_non_ascii_glyph(
        &mut self,
        c: char,
        style: FontStyle,
        wide_slot: bool,
    ) -> &CachedGlyph {
        if self.cache.len() > GLYPH_CACHE_LIMIT {
            self.evict_coldest();
        }

        let wide = wide_slot && is_nerd_icon(c);
        let key = glyph_key(c, style, wide);
        self.clock = self.clock.wrapping_add(1);
        let clock = self.clock;
        if !self.cache.contains_key(&key) {
            let mut glyph = self.rasterize_glyph(c, style, wide);
            glyph.last_used = clock;
            self.cache.insert(key, glyph);
        }
        let glyph = self.cache.get_mut(&key).unwrap();
        glyph.last_used = clock;
        glyph
    }

    /// Drops the `GLYPH_CACHE_EVICT` least recently used glyphs instead of wiping
    /// the whole cache: only the coldest rasterizations are redone afterwards.
    fn evict_coldest(&mut self) {
        if self.cache.len() <= GLYPH_CACHE_EVICT {
            return;
        }
        let mut clocks: Vec<u64> = self.cache.values().map(|g| g.last_used).collect();
        clocks.sort_unstable();
        // Drop the GLYPH_CACHE_EVICT coldest entries; duplicates at the threshold
        // are kept, so at least `len - GLYPH_CACHE_EVICT` entries survive.
        let threshold = clocks[GLYPH_CACHE_EVICT];
        self.cache.retain(|_, g| g.last_used >= threshold);
    }

    fn rasterize_glyph(&mut self, c: char, style: FontStyle, wide_icon: bool) -> CachedGlyph {
        // Scalar metrics copied out before the font borrow: `select_font` borrows
        // the atlas (it may materialize a fallback face), so the fields it needs
        // afterwards cannot be read through `self` while the `FontRef` lives.
        let font_size = self.font_size;
        let atlas_scale = self.scale;
        let cell_width = self.cell_width;
        let cell_height = self.cell_height;
        let (font, is_fallback) = self.select_font(c, style);
        // Primary/bold/italic use the shared `self.scale` (S4); fallback faces (e.g. CJK)
        // resolve their own `PxScale` from `self.font_size` so differing em metrics stay balanced.
        let scale = if is_fallback {
            resolve_scale(&font, font_size)
        } else {
            atlas_scale
        };
        let glyph_id = font.glyph_id(c);

        if wide_icon {
            let nat_scaled = font.as_scaled(scale);
            let nat_glyph = glyph_id.with_scale_and_position(scale, ab_glyph::point(0.0, 0.0));
            if let Some(nat_outlined) = nat_scaled.outline_glyph(nat_glyph) {
                let nb = nat_outlined.px_bounds();
                let nat_w = nb.width();
                let nat_h = nb.height();
                if nat_w > 0.0 && nat_h > 0.0 {
                    let slot_w = (cell_width * 2) as f32;
                    let max_w = (slot_w - 2.0).max(cell_width as f32);
                    let max_h = (cell_height as f32 * 0.80).max(1.0);
                    let factor = (max_w / nat_w).min(max_h / nat_h).clamp(1.0, 1.75);
                    let icon_scale = PxScale {
                        x: scale.x * factor,
                        y: scale.y * factor,
                    };
                    let icon_scaled = font.as_scaled(icon_scale);
                    let icon_glyph =
                        glyph_id.with_scale_and_position(icon_scale, ab_glyph::point(0.0, 0.0));
                    if let Some(outlined) = icon_scaled.outline_glyph(icon_glyph) {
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
                        let xmin = (((cell_width * 2) as i32 - width as i32) / 2).max(0);
                        let y_offset =
                            ((cell_height as i32 - height as i32) / 2) - self.baseline;
                        return CachedGlyph {
                            metrics: GlyphMetrics {
                                width,
                                height,
                                xmin,
                                y_offset,
                            },
                            bitmap: bitmap.into_boxed_slice(),
                            last_used: 0,
                        };
                    }
                }
            }
        }

        let scaled = font.as_scaled(scale);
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
                bitmap: bitmap.into_boxed_slice(),
                last_used: 0,
            }
        } else {
            CachedGlyph {
                metrics: GlyphMetrics {
                    width: 0,
                    height: 0,
                    xmin: 0,
                    y_offset: 0,
                },
                bitmap: Box::new([]),
                last_used: 0,
            }
        }
    }

    fn primary_for(&self, style: FontStyle) -> &MappedFont {
        match style {
            FontStyle::Bold => self.bold.as_ref().unwrap_or(&self.regular),
            FontStyle::Italic => self.italic.as_ref().unwrap_or(&self.regular),
            FontStyle::Regular => &self.regular,
        }
    }

    fn select_font(&mut self, c: char, style: FontStyle) -> (FontRef<'_>, bool) {
        if self.primary_for(style).as_ref().glyph_id(c).0 != 0 {
            return (self.primary_for(style).as_ref(), false);
        }
        if self.regular.as_ref().glyph_id(c).0 != 0 {
            return (self.regular.as_ref(), false);
        }
        // Fallbacks are materialized on demand, one at a time, and only as far
        // as the lookup needs: the first face with the glyph wins.
        let mut found: Option<usize> = None;
        for (i, slot) in self.fallbacks.iter_mut().enumerate() {
            slot.materialize();
            if let LazyFont::Open(fb) = slot {
                if fb.as_ref().glyph_id(c).0 != 0 {
                    found = Some(i);
                    break;
                }
            }
        }
        if let Some(i) = found {
            if let LazyFont::Open(fb) = &self.fallbacks[i] {
                return (fb.as_ref(), true);
            }
        }
        (self.primary_for(style).as_ref(), false)
    }
}

/// Private Use Area Nerd Font icons (excluding Powerline separators `U+E0B0..=U+E0DF`,
/// which must stay flush to a single cell so adjacent prompt segments join seamlessly).
#[inline]
pub fn is_nerd_icon(c: char) -> bool {
    match c as u32 {
        0xE0B0..=0xE0DF => false,
        0xE000..=0xF8FF | 0xF0000..=0xFFFFD => true,
        _ => false,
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

fn resolve_font_face(query: &str) -> Option<(PathBuf, u32)> {
    let out = Command::new("fc-match")
        .args(["--format=%{file}\n%{index}", query])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut lines = stdout.lines();
    let path_str = lines.next()?.trim();
    if path_str.is_empty() {
        return None;
    }
    let index = lines
        .next()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(0);
    let p = PathBuf::from(path_str);
    if p.exists() {
        Some((p, index))
    } else {
        None
    }
}

#[allow(dead_code)]
fn resolve_font_path(family: &str, style: &str) -> Option<PathBuf> {
    resolve_font_face(&format!("{}:style={}", family, style)).map(|(p, _)| p)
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

    #[test]
    fn nerd_icon_detection_excludes_powerline_separators_and_ascii() {
        assert!(is_nerd_icon('\u{F303}')); // Arch logo
        assert!(is_nerd_icon('\u{F07C}')); // Open folder
        assert!(is_nerd_icon('\u{E702}')); // Git wordmark
        assert!(is_nerd_icon('\u{F126}')); // Git branch
        assert!(is_nerd_icon('\u{F024B}')); // Material Design supplementary PUA
        assert!(!is_nerd_icon('\u{E0B0}')); // Powerline right triangle
        assert!(!is_nerd_icon('\u{E0B2}')); // Powerline left triangle
        assert!(!is_nerd_icon('A'));
        assert!(!is_nerd_icon('╭'));
    }

    #[test]
    fn wide_slot_scales_mono_nerd_icons_without_touching_powerline_or_text() {
        let Ok(mut atlas) = FontAtlas::load("OpenMono Nerd", 11.25, 0) else {
            return;
        };
        let cw = atlas.cell_width;
        let ch = atlas.cell_height;
        // Normal ASCII 'M' is identical in narrow and wide slots.
        let m_narrow = atlas.get_glyph_in_slot('M', FontStyle::Regular, false).metrics;
        let m_wide = atlas.get_glyph_in_slot('M', FontStyle::Regular, true).metrics;
        assert_eq!((m_narrow.width, m_narrow.height), (m_wide.width, m_wide.height));

        // Powerline separator U+E0B0 is untouched in wide slot.
        let pl_narrow = atlas.get_glyph_in_slot('\u{E0B0}', FontStyle::Regular, false).metrics;
        let pl_wide = atlas.get_glyph_in_slot('\u{E0B0}', FontStyle::Regular, true).metrics;
        assert_eq!((pl_narrow.width, pl_narrow.height), (pl_wide.width, pl_wide.height));

        // Nerd Font icons expand cleanly into the two-cell slot and stay inside the row height.
        for icon in ['\u{F303}', '\u{F07C}', '\u{E702}', '\u{F126}'] {
            let narrow = atlas.get_glyph_in_slot(icon, FontStyle::Regular, false).metrics;
            let wide = atlas.get_glyph_in_slot(icon, FontStyle::Regular, true).metrics;
            assert!(
                wide.width > narrow.width && wide.height > narrow.height,
                "icon U+{:04X} should grow in wide slot: narrow={}x{}, wide={}x{}",
                icon as u32, narrow.width, narrow.height, wide.width, wide.height
            );
            assert!(wide.width <= cw * 2, "wide icon must fit inside 2 cells");
            assert!(wide.height <= ch, "wide icon must fit inside row height");
        }
    }

    #[test]
    fn fallback_faces_open_only_when_a_glyph_needs_them() {
        let Ok(mut atlas) = FontAtlas::load("OpenMono Nerd", 11.25, 0) else {
            return;
        };
        // Nothing is mapped eagerly: every fallback starts pending, so the CJK
        // collections cost neither startup time nor RSS on a session that never
        // draws one of their glyphs.
        assert!(
            atlas.fallbacks.iter().all(|f| matches!(f, LazyFont::Pending(_, _))),
            "no fallback face may be opened by FontAtlas::load"
        );
        // Asking for a glyph the primary face lacks resolves it through a
        // fallback and materializes exactly the faces the lookup needed.
        if atlas.fallbacks.is_empty() {
            return;
        }
        let gm = atlas.get_glyph('日', FontStyle::Regular).metrics;
        assert!(gm.width > 0 && gm.height > 0);
        let open = atlas
            .fallbacks
            .iter()
            .filter(|f| matches!(f, LazyFont::Open(_)))
            .count();
        assert!(open >= 1, "the face used for '日' must be open");
        assert!(open < atlas.fallbacks.len(), "later fallbacks stay untouched");
    }

    #[test]
    fn cjk_japanese_glyphs_resolve_via_fallback_face() {
        let Ok(mut atlas) = FontAtlas::load("OpenMono Nerd", 11.25, 0) else {
            return;
        };
        let cw = atlas.cell_width;
        for ch in ['端', '末', '接', '続', '待', '機', '異', '常', 'ハ', 'レ'] {
            let (font, is_fb) = atlas.select_font(ch, FontStyle::Regular);
            assert!(
                font.glyph_id(ch).0 != 0,
                "CJK glyph '{}' (U+{:04X}) must not fall back to missing .notdef",
                ch,
                ch as u32
            );
            assert!(is_fb, "CJK glyph '{}' should resolve through fallback", ch);
            let gm = atlas.get_glyph(ch, FontStyle::Regular).metrics;
            assert!(
                gm.width > 0 && gm.height > 0 && gm.width <= cw * 2 + 2,
                "CJK glyph '{}' metrics invalid: {}x{} (2*cw={})",
                ch,
                gm.width,
                gm.height,
                cw * 2
            );
        }
    }
}
