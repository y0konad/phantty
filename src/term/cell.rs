//! Compact terminal cell representation.
//! Designed for minimal memory footprint (~16 bytes per cell).

/// RGB color packed into 3 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    #[inline]
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    #[inline]
    pub const fn from_u32(hex: u32) -> Self {
        Self {
            r: ((hex >> 16) & 0xFF) as u8,
            g: ((hex >> 8) & 0xFF) as u8,
            b: (hex & 0xFF) as u8,
        }
    }

    #[allow(dead_code)]
    #[inline]
    pub const fn to_u32(self) -> u32 {
        ((self.r as u32) << 16) | ((self.g as u32) << 8) | (self.b as u32)
    }

    /// Dimmed color (~66% brightness) for SGR dim/faint attribute.
    #[inline]
    pub const fn dimmed(self) -> Self {
        Self {
            r: ((self.r as u16 * 2) / 3) as u8,
            g: ((self.g as u16 * 2) / 3) as u8,
            b: ((self.b as u16 * 2) / 3) as u8,
        }
    }
}

/// Terminal color: default theme color, 256-color indexed, or 24-bit TrueColor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Color {
    DefaultFg,
    DefaultBg,
    Indexed(u8),
    Rgb(Rgb),
}

impl Color {
    /// 24-bit truecolor from a packed `0xRRGGBB` word.
    #[inline]
    pub const fn from_u32(hex: u32) -> Self {
        Color::Rgb(Rgb::from_u32(hex))
    }
}

/// Bitflags for cell text attributes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CellFlags(u16);

impl CellFlags {
    pub const NONE: Self = Self(0);
    pub const BOLD: Self = Self(1 << 0);
    pub const DIM: Self = Self(1 << 1);
    pub const ITALIC: Self = Self(1 << 2);
    pub const UNDERLINE: Self = Self(1 << 3);
    pub const BLINK: Self = Self(1 << 4);
    pub const INVERSE: Self = Self(1 << 5);
    pub const HIDDEN: Self = Self(1 << 6);
    pub const STRIKETHROUGH: Self = Self(1 << 7);
    pub const WIDE_CHAR: Self = Self(1 << 8);
    pub const WIDE_SPACER: Self = Self(1 << 9);
    /// Soft-wrap marker: this cell ends a row that continues in the next one, because
    /// autowrap moved the cursor down instead of a hard newline. It rides on the last
    /// cell of the row so it survives in `scrollback`, which stores bare `Vec<Cell>`.
    pub const WRAPLINE: Self = Self(1 << 10);

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[inline]
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    #[inline]
    pub fn remove(&mut self, other: Self) {
        self.0 &= !other.0;
    }

    #[cfg(test)]
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// A single cell in the terminal grid.
///
/// Packed into 12 bytes: one word holds the code point (21 bits) and the
/// attribute flags (11 bits), and one word each holds the foreground and
/// background color (2-bit kind + 24-bit payload). `size_of::<Cell>() == 12`
/// is asserted by the tests; the scrollback of a 1920x1080 window holds 10 000
/// of these rows, so the packed layout is 25% of the memory of four plain
/// fields.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    text: u32,
    fg: u32,
    bg: u32,
}

impl std::fmt::Debug for Cell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cell")
            .field("c", &self.c())
            .field("fg", &self.fg())
            .field("bg", &self.bg())
            .field("flags", &self.flags())
            .finish()
    }
}

const CODE_MASK: u32 = 0x001F_FFFF;
const FLAGS_SHIFT: u32 = 21;
/// Unused bit 29 inside `Cell::bg` marks a fixed-width prompt/HUD row (`NO_REFLOW`)
/// stored on cell 0 of the row. Survives scrollback trimming with zero extra bytes
/// (`size_of::<Cell>() == 12`) and is masked out by `unpack_color`.
const NO_REFLOW_BIT: u32 = 1 << 29;

impl Default for Cell {
    #[inline]
    fn default() -> Self {
        Self::new(' ', Color::DefaultFg, Color::DefaultBg, CellFlags::NONE)
    }
}

impl Cell {
    #[inline]
    pub fn new(c: char, fg: Color, bg: Color, flags: CellFlags) -> Self {
        Self {
            text: (c as u32 & CODE_MASK) | ((flags.0 as u32) << FLAGS_SHIFT),
            fg: pack_color(fg),
            bg: pack_color(bg),
        }
    }

    #[inline]
    pub fn blank_with_bg(bg: Color) -> Self {
        Self::new(' ', Color::DefaultFg, bg, CellFlags::NONE)
    }

    #[inline]
    pub fn c(&self) -> char {
        char::from_u32(self.text & CODE_MASK).unwrap_or(' ')
    }

    #[inline]
    pub fn set_c(&mut self, c: char) {
        self.text = (self.text & !CODE_MASK) | (c as u32 & CODE_MASK);
    }

    #[inline]
    pub fn flags(&self) -> CellFlags {
        CellFlags((self.text >> FLAGS_SHIFT) as u16)
    }

    #[inline]
    pub fn set_flags(&mut self, flags: CellFlags) {
        self.text = (self.text & CODE_MASK) | ((flags.0 as u32) << FLAGS_SHIFT);
    }

    #[inline]
    pub fn insert_flag(&mut self, flag: CellFlags) {
        let mut flags = self.flags();
        flags.insert(flag);
        self.set_flags(flags);
    }

    #[inline]
    pub fn remove_flag(&mut self, flag: CellFlags) {
        let mut flags = self.flags();
        flags.remove(flag);
        self.set_flags(flags);
    }

    #[inline]
    pub fn fg(&self) -> Color {
        unpack_color(self.fg)
    }

    #[inline]
    pub fn set_fg(&mut self, color: Color) {
        self.fg = pack_color(color);
    }

    #[inline]
    pub fn bg(&self) -> Color {
        unpack_color(self.bg)
    }

    #[inline]
    pub fn set_bg(&mut self, color: Color) {
        self.bg = (self.bg & NO_REFLOW_BIT) | pack_color(color);
    }

    #[inline]
    pub fn no_reflow(&self) -> bool {
        (self.bg & NO_REFLOW_BIT) != 0
    }

    #[inline]
    pub fn set_no_reflow(&mut self, value: bool) {
        if value {
            self.bg |= NO_REFLOW_BIT;
        } else {
            self.bg &= !NO_REFLOW_BIT;
        }
    }

    /// True if this cell is visually blank with default colors and no text attributes
    /// (ignoring row-level metadata bits like `NO_REFLOW`).
    #[inline]
    pub fn is_default_blank(&self) -> bool {
        self.text == Cell::default().text
            && self.fg == Cell::default().fg
            && (self.bg & !NO_REFLOW_BIT) == Cell::default().bg
    }
}

#[inline]
fn pack_color(color: Color) -> u32 {
    match color {
        Color::DefaultFg => 0,
        Color::DefaultBg => 1 << 30,
        Color::Indexed(i) => (2 << 30) | i as u32,
        Color::Rgb(rgb) => (3 << 30) | rgb.to_u32(),
    }
}

#[inline]
fn unpack_color(raw: u32) -> Color {
    match raw >> 30 {
        0 => Color::DefaultFg,
        1 => Color::DefaultBg,
        2 => Color::Indexed((raw & 0xFF) as u8),
        _ => Color::from_u32(raw & 0x00FF_FFFF),
    }
}

/// Convert a 256-color index (0..=255) into RGB using the theme's 16-color palette.
#[cfg(test)]
pub fn resolve_color(color: Color, default_fg: Rgb, default_bg: Rgb, palette: &[Rgb; 16]) -> Rgb {
    match color {
        Color::DefaultFg => default_fg,
        Color::DefaultBg => default_bg,
        Color::Rgb(rgb) => rgb,
        Color::Indexed(idx) => {
            if idx < 16 {
                palette[idx as usize]
            } else if idx < 232 {
                // 6x6x6 color cube
                let i = idx - 16;
                let r = i / 36;
                let g = (i % 36) / 6;
                let b = i % 6;
                let to_val = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
                Rgb::new(to_val(r), to_val(g), to_val(b))
            } else {
                // 24-step grayscale ramp (232..=255)
                let v = 8 + (idx - 232) * 10;
                Rgb::new(v, v, v)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cell_is_twelve_bytes() {
        assert_eq!(std::mem::size_of::<Cell>(), 12);
        assert_eq!(std::mem::align_of::<Cell>(), 4);
        assert_eq!(std::mem::size_of::<Color>(), 4);
        assert_eq!(std::mem::size_of::<CellFlags>(), 2);
    }

    #[test]
    fn packing_round_trips_every_field() {
        let colors = [
            Color::DefaultFg,
            Color::DefaultBg,
            Color::Indexed(0),
            Color::Indexed(255),
            Color::Rgb(Rgb::new(0, 0, 0)),
            Color::Rgb(Rgb::new(200, 30, 40)),
            Color::Rgb(Rgb::new(255, 255, 255)),
        ];
        for fg in colors {
            for bg in colors {
                let mut cell = Cell::new('X', fg, bg, CellFlags::BOLD);
                assert_eq!(cell.c(), 'X');
                assert_eq!(cell.fg(), fg);
                assert_eq!(cell.bg(), bg);
                assert_eq!(cell.flags(), CellFlags::BOLD);
                cell.set_c('\u{10FFFF}');
                assert_eq!(cell.c(), '\u{10FFFF}');
                assert_eq!(cell.fg(), fg);
                assert_eq!(cell.flags(), CellFlags::BOLD);
            }
        }
    }

    #[test]
    fn flags_never_leak_into_the_code_point_and_vice_way() {
        let mut cell = Cell::default();
        for c in [' ', 'A', '\u{7F}', '\u{80}', '\u{4E00}', '\u{1F600}', '\u{10FFFF}'] {
            cell.set_c(c);
            assert_eq!(cell.c(), c);
        }
        let all = [
            CellFlags::BOLD,
            CellFlags::DIM,
            CellFlags::ITALIC,
            CellFlags::UNDERLINE,
            CellFlags::BLINK,
            CellFlags::INVERSE,
            CellFlags::HIDDEN,
            CellFlags::STRIKETHROUGH,
            CellFlags::WIDE_CHAR,
            CellFlags::WIDE_SPACER,
            CellFlags::WRAPLINE,
        ];
        cell.set_c('A');
        for flag in all {
            cell.insert_flag(flag);
            assert!(cell.flags().contains(flag));
            assert_eq!(cell.c(), 'A');
        }
        for flag in all {
            cell.remove_flag(flag);
            assert!(!cell.flags().contains(flag));
            assert_eq!(cell.c(), 'A');
        }
        assert!(cell.flags().is_empty());
        cell.set_flags(CellFlags::WRAPLINE);
        assert_eq!(cell.flags(), CellFlags::WRAPLINE);
        assert_eq!(cell.c(), 'A');
    }

    #[test]
    fn blank_with_bg_keeps_the_background_only() {
        let cell = Cell::blank_with_bg(Color::Indexed(44));
        assert_eq!(cell.c(), ' ');
        assert_eq!(cell.fg(), Color::DefaultFg);
        assert_eq!(cell.bg(), Color::Indexed(44));
        assert!(cell.flags().is_empty());
    }

    #[test]
    fn no_reflow_bit_never_leaks_into_bg_color() {
        for bg in [
            Color::DefaultFg,
            Color::DefaultBg,
            Color::Indexed(7),
            Color::Indexed(244),
            Color::Rgb(Rgb::new(0x12, 0x34, 0x56)),
            Color::Rgb(Rgb::new(0xFF, 0xFF, 0xFF)),
        ] {
            let mut cell = Cell::new('┌', Color::DefaultFg, bg, CellFlags::NONE);
            assert!(!cell.no_reflow());
            cell.set_no_reflow(true);
            assert!(cell.no_reflow());
            assert_eq!(cell.bg(), bg, "bg must unpack identically with NO_REFLOW set");
            cell.set_bg(Color::Indexed(12));
            assert!(cell.no_reflow(), "set_bg preserves NO_REFLOW");
            assert_eq!(cell.bg(), Color::Indexed(12));
            cell.set_no_reflow(false);
            assert!(!cell.no_reflow());
            assert_eq!(cell.bg(), Color::Indexed(12));
        }
    }
}
