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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    pub c: char,
    pub fg: Color,
    pub bg: Color,
    pub flags: CellFlags,
}

impl Default for Cell {
    #[inline]
    fn default() -> Self {
        Self {
            c: ' ',
            fg: Color::DefaultFg,
            bg: Color::DefaultBg,
            flags: CellFlags::NONE,
        }
    }
}

impl Cell {
    #[inline]
    pub fn blank_with_bg(bg: Color) -> Self {
        Self {
            c: ' ',
            fg: Color::DefaultFg,
            bg,
            flags: CellFlags::NONE,
        }
    }
}

/// Convert a 256-color index (0..=255) into RGB using the theme's 16-color palette.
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
