//! Configuration (`key = value`) and built-in color themes.
//! Default path: `~/.config/phantty/config` (or `$XDG_CONFIG_HOME/phantty/config`).

use std::path::{Path, PathBuf};

use crate::term::cell::Rgb;
use crate::term::CursorStyle;

#[derive(Debug, Clone)]
pub struct Theme {
    pub name: &'static str,
    pub background: Rgb,
    pub foreground: Rgb,
    pub cursor: Rgb,
    pub selection_bg: Rgb,
    pub selection_fg: Rgb,
    pub palette: [Rgb; 16],
}

pub const BUILTIN_THEMES: &[Theme] = &[
    // Phantty default dark aesthetic
    Theme {
        name: "phantty-default",
        background: Rgb::from_u32(0x000000),
        foreground: Rgb::from_u32(0xFFFFFF),
        cursor: Rgb::from_u32(0xFFFFFF),
        selection_bg: Rgb::from_u32(0x3E4451),
        selection_fg: Rgb::from_u32(0xFFFFFF),
        palette: [
            Rgb::from_u32(0x1D1F21), // 0 black
            Rgb::from_u32(0xCC6666), // 1 red
            Rgb::from_u32(0xB5BD68), // 2 green
            Rgb::from_u32(0xF0C674), // 3 yellow
            Rgb::from_u32(0x81A2BE), // 4 blue
            Rgb::from_u32(0xB294BB), // 5 magenta
            Rgb::from_u32(0x8ABEB7), // 6 cyan
            Rgb::from_u32(0xC5C8C6), // 7 white
            Rgb::from_u32(0x666666), // 8 bright black
            Rgb::from_u32(0xD54E53), // 9 bright red
            Rgb::from_u32(0xB9CA4A), // 10 bright green
            Rgb::from_u32(0xE7C547), // 11 bright yellow
            Rgb::from_u32(0x7AA6DA), // 12 bright blue
            Rgb::from_u32(0xC397D8), // 13 bright magenta
            Rgb::from_u32(0x70C0B1), // 14 bright cyan
            Rgb::from_u32(0xEAEAEA), // 15 bright white
        ],
    },
    Theme {
        name: "catppuccin-mocha",
        background: Rgb::from_u32(0x1E1E2E),
        foreground: Rgb::from_u32(0xCDD6F4),
        cursor: Rgb::from_u32(0xF5E0DC),
        selection_bg: Rgb::from_u32(0x585B70),
        selection_fg: Rgb::from_u32(0xCDD6F4),
        palette: [
            Rgb::from_u32(0x45475A),
            Rgb::from_u32(0xF38BA8),
            Rgb::from_u32(0xA6E3A1),
            Rgb::from_u32(0xF9E2AF),
            Rgb::from_u32(0x89B4FA),
            Rgb::from_u32(0xF5C2E7),
            Rgb::from_u32(0x94E2D5),
            Rgb::from_u32(0xBAC2DE),
            Rgb::from_u32(0x585B70),
            Rgb::from_u32(0xF38BA8),
            Rgb::from_u32(0xA6E3A1),
            Rgb::from_u32(0xF9E2AF),
            Rgb::from_u32(0x89B4FA),
            Rgb::from_u32(0xF5C2E7),
            Rgb::from_u32(0x94E2D5),
            Rgb::from_u32(0xA6ADC8),
        ],
    },
    Theme {
        name: "tokyo-night",
        background: Rgb::from_u32(0x1A1B26),
        foreground: Rgb::from_u32(0xC0CAF5),
        cursor: Rgb::from_u32(0xC0CAF5),
        selection_bg: Rgb::from_u32(0x33467C),
        selection_fg: Rgb::from_u32(0xC0CAF5),
        palette: [
            Rgb::from_u32(0x15161E),
            Rgb::from_u32(0xF7768E),
            Rgb::from_u32(0x9ECE6A),
            Rgb::from_u32(0xE0AF68),
            Rgb::from_u32(0x7AA2F7),
            Rgb::from_u32(0xBB9AF7),
            Rgb::from_u32(0x7DCFFF),
            Rgb::from_u32(0xA9B1D6),
            Rgb::from_u32(0x414868),
            Rgb::from_u32(0xF7768E),
            Rgb::from_u32(0x9ECE6A),
            Rgb::from_u32(0xE0AF68),
            Rgb::from_u32(0x7AA2F7),
            Rgb::from_u32(0xBB9AF7),
            Rgb::from_u32(0x7DCFFF),
            Rgb::from_u32(0xC0CAF5),
        ],
    },
    Theme {
        name: "gruvbox-dark",
        background: Rgb::from_u32(0x282828),
        foreground: Rgb::from_u32(0xEBDBB2),
        cursor: Rgb::from_u32(0xEBDBB2),
        selection_bg: Rgb::from_u32(0x504945),
        selection_fg: Rgb::from_u32(0xEBDBB2),
        palette: [
            Rgb::from_u32(0x282828),
            Rgb::from_u32(0xCC241D),
            Rgb::from_u32(0x98971A),
            Rgb::from_u32(0xD79921),
            Rgb::from_u32(0x458588),
            Rgb::from_u32(0xB16286),
            Rgb::from_u32(0x689D6A),
            Rgb::from_u32(0xA89984),
            Rgb::from_u32(0x928374),
            Rgb::from_u32(0xFB4934),
            Rgb::from_u32(0xB8BB26),
            Rgb::from_u32(0xFABD2F),
            Rgb::from_u32(0x83A598),
            Rgb::from_u32(0xD3869B),
            Rgb::from_u32(0x8EC07C),
            Rgb::from_u32(0xEBDBB2),
        ],
    },
    Theme {
        name: "dracula",
        background: Rgb::from_u32(0x282A36),
        foreground: Rgb::from_u32(0xF8F8F2),
        cursor: Rgb::from_u32(0xF8F8F2),
        selection_bg: Rgb::from_u32(0x44475A),
        selection_fg: Rgb::from_u32(0xF8F8F2),
        palette: [
            Rgb::from_u32(0x21222C),
            Rgb::from_u32(0xFF5555),
            Rgb::from_u32(0x50FA7B),
            Rgb::from_u32(0xF1FA8C),
            Rgb::from_u32(0xBD93F9),
            Rgb::from_u32(0xFF79C6),
            Rgb::from_u32(0x8BE9FD),
            Rgb::from_u32(0xF8F8F2),
            Rgb::from_u32(0x6272A4),
            Rgb::from_u32(0xFF6E6E),
            Rgb::from_u32(0x69FF94),
            Rgb::from_u32(0xFFFFA5),
            Rgb::from_u32(0xD6ACFF),
            Rgb::from_u32(0xFF92DF),
            Rgb::from_u32(0xA4FFFF),
            Rgb::from_u32(0xFFFFFF),
        ],
    },
    Theme {
        name: "nord",
        background: Rgb::from_u32(0x2E3440),
        foreground: Rgb::from_u32(0xD8DEE9),
        cursor: Rgb::from_u32(0xD8DEE9),
        selection_bg: Rgb::from_u32(0x4C566A),
        selection_fg: Rgb::from_u32(0xECEFF4),
        palette: [
            Rgb::from_u32(0x3B4252),
            Rgb::from_u32(0xBF616A),
            Rgb::from_u32(0xA3BE8C),
            Rgb::from_u32(0xEBCB8B),
            Rgb::from_u32(0x81A1C1),
            Rgb::from_u32(0xB48EAD),
            Rgb::from_u32(0x88C0D0),
            Rgb::from_u32(0xE5E9F0),
            Rgb::from_u32(0x4C566A),
            Rgb::from_u32(0xBF616A),
            Rgb::from_u32(0xA3BE8C),
            Rgb::from_u32(0xEBCB8B),
            Rgb::from_u32(0x81A1C1),
            Rgb::from_u32(0xB48EAD),
            Rgb::from_u32(0x8FBCBB),
            Rgb::from_u32(0xECEFF4),
        ],
    },
];

pub fn find_theme(name: &str) -> Option<&'static Theme> {
    let needle = name.trim().to_ascii_lowercase().replace(' ', "-");
    BUILTIN_THEMES
        .iter()
        .find(|t| t.name.eq_ignore_ascii_case(&needle))
}

/// Documented ceiling for `line-trim` (S3/S4): the most pixels the cell may lose from
/// its top. Larger values are clamped instead of rejected, like every other integer
/// key here. `font.rs` uses the same constant when it applies the trim to the cell
/// metrics, so the config range and the metrics arithmetic cannot disagree.
pub const MAX_LINE_TRIM: u32 = 8;

#[derive(Debug, Clone)]
pub struct Config {
    pub font_family: String,
    pub font_size: f32,
    pub theme_name: String,
    pub background: Rgb,
    /// Background opacity in `0.0..=1.0` (1.0 = fully opaque). The default 0.75 means
    /// 75% opaque / 25% transparent: the background is blended with what is behind the
    /// window. The default background stays pure black (`#000000`).
    pub background_opacity: f32,
    pub foreground: Rgb,
    pub cursor_color: Rgb,
    pub selection_bg: Rgb,
    pub selection_fg: Rgb,
    pub palette: [Rgb; 16],
    pub cursor_style: CursorStyle,
    pub window_padding_x: u32,
    pub window_padding_y: u32,
    /// Pixels of the cell's leading removed from the top (S3); `0` is today's rendering.
    pub line_trim: u32,
    pub scrollback_limit: usize,
    pub shell: String,
    pub window_width: u32,
    pub window_height: u32,
}

impl Default for Config {
    fn default() -> Self {
        let theme = &BUILTIN_THEMES[0];
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".to_string());
        Self {
            font_family: String::from("JetBrainsMono Nerd Font Mono"),
            font_size: 14.0,
            theme_name: theme.name.to_string(),
            background: theme.background,
            background_opacity: 0.75,
            foreground: theme.foreground,
            cursor_color: theme.cursor,
            selection_bg: theme.selection_bg,
            selection_fg: theme.selection_fg,
            palette: theme.palette,
            cursor_style: CursorStyle::Block,
            window_padding_x: 8,
            window_padding_y: 8,
            line_trim: 0,
            scrollback_limit: 10_000,
            shell,
            window_width: 960,
            window_height: 600,
        }
    }
}

impl Config {
    pub fn default_config_path() -> Option<PathBuf> {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            if !xdg.is_empty() {
                return Some(PathBuf::from(xdg).join("phantty").join("config"));
            }
        }
        std::env::var("HOME")
            .ok()
            .map(|h| PathBuf::from(h).join(".config").join("phantty").join("config"))
    }

    pub fn load(path: Option<&Path>) -> Self {
        let mut cfg = Self::default();
        let target = path
            .map(PathBuf::from)
            .or_else(Self::default_config_path);

        if let Some(p) = target {
            if let Ok(contents) = std::fs::read_to_string(&p) {
                cfg.apply_str(&contents);
            }
        }
        cfg
    }

    pub fn apply_str(&mut self, contents: &str) {
        for raw_line in contents.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let key = k.trim();
            let val = v.trim().trim_matches('"').trim_matches('\'');

            match key {
                "font-family" => {
                    if !val.is_empty() {
                        self.font_family = val.to_string();
                    }
                }
                "font-size" => {
                    if let Ok(sz) = val.parse::<f32>() {
                        self.font_size = sz.clamp(6.0, 72.0);
                    }
                }
                "theme" => {
                    if let Some(t) = find_theme(val) {
                        self.theme_name = t.name.to_string();
                        self.background = t.background;
                        self.foreground = t.foreground;
                        self.cursor_color = t.cursor;
                        self.selection_bg = t.selection_bg;
                        self.selection_fg = t.selection_fg;
                        self.palette = t.palette;
                    }
                }
                "background" => {
                    if let Some(c) = parse_hex_color(val) {
                        self.background = c;
                    }
                }
                "background-opacity" => {
                    if let Some(pct) = val.strip_suffix('%') {
                        if let Ok(p) = pct.trim().parse::<f32>() {
                            if p.is_finite() {
                                self.background_opacity = (p / 100.0).clamp(0.0, 1.0);
                            }
                        }
                    } else if let Ok(op) = val.parse::<f32>() {
                        if op.is_finite() {
                            self.background_opacity = op.clamp(0.0, 1.0);
                        }
                    }
                }
                "foreground" => {
                    if let Some(c) = parse_hex_color(val) {
                        self.foreground = c;
                    }
                }
                "cursor-color" => {
                    if let Some(c) = parse_hex_color(val) {
                        self.cursor_color = c;
                    }
                }
                "selection-background" => {
                    if let Some(c) = parse_hex_color(val) {
                        self.selection_bg = c;
                    }
                }
                "selection-foreground" => {
                    if let Some(c) = parse_hex_color(val) {
                        self.selection_fg = c;
                    }
                }
                "palette" => {
                    // Palette format: palette = 0=#1d1f21
                    if let Some((idx_str, hex_str)) = val.split_once('=') {
                        if let (Ok(idx), Some(rgb)) =
                            (idx_str.trim().parse::<usize>(), parse_hex_color(hex_str))
                        {
                            if idx < 16 {
                                self.palette[idx] = rgb;
                            }
                        }
                    }
                }
                "cursor-style" => {
                    self.cursor_style = match val.to_ascii_lowercase().as_str() {
                        "bar" | "beam" => CursorStyle::Bar,
                        "underline" => CursorStyle::Underline,
                        _ => CursorStyle::Block,
                    };
                }
                "window-padding-x" => {
                    if let Ok(px) = val.parse::<u32>() {
                        self.window_padding_x = px.min(128);
                    }
                }
                "window-padding-y" => {
                    if let Ok(py) = val.parse::<u32>() {
                        self.window_padding_y = py.min(128);
                    }
                }
                "line-trim" => {
                    if let Ok(t) = val.parse::<u32>() {
                        self.line_trim = t.min(MAX_LINE_TRIM);
                    }
                }
                "scrollback-limit" => {
                    if let Ok(lim) = val.parse::<usize>() {
                        self.scrollback_limit = lim.min(1_000_000);
                    }
                }
                "shell" | "command" => {
                    if !val.is_empty() {
                        self.shell = val.to_string();
                    }
                }
                "window-width" => {
                    if let Ok(w) = val.parse::<u32>() {
                        self.window_width = w.clamp(200, 7680);
                    }
                }
                "window-height" => {
                    if let Ok(h) = val.parse::<u32>() {
                        self.window_height = h.clamp(120, 4320);
                    }
                }
                _ => {}
            }
        }
    }

    pub fn format_display(&self) -> String {
        let style_str = match self.cursor_style {
            CursorStyle::Block => "block",
            CursorStyle::Bar => "bar",
            CursorStyle::Underline => "underline",
        };
        format!(
            "# Phantty configuration (key = value syntax)\n\
             font-family = \"{}\"\n\
             font-size = {}\n\
             theme = {}\n\
             background = #{:02x}{:02x}{:02x}\n\
             background-opacity = {:.2}\n\
             foreground = #{:02x}{:02x}{:02x}\n\
             cursor-color = #{:02x}{:02x}{:02x}\n\
             cursor-style = {}\n\
             window-padding-x = {}\n\
             window-padding-y = {}\n\
             line-trim = {}\n\
             scrollback-limit = {}\n\
             shell = {}\n",
            self.font_family,
            self.font_size,
            self.theme_name,
            self.background.r,
            self.background.g,
            self.background.b,
            self.background_opacity,
            self.foreground.r,
            self.foreground.g,
            self.foreground.b,
            self.cursor_color.r,
            self.cursor_color.g,
            self.cursor_color.b,
            style_str,
            self.window_padding_x,
            self.window_padding_y,
            self.line_trim,
            self.scrollback_limit,
            self.shell,
        )
    }
}

pub fn parse_hex_color(s: &str) -> Option<Rgb> {
    let hex = s.trim().trim_start_matches('#');
    if hex.len() != 6 {
        return None;
    }
    let val = u32::from_str_radix(hex, 16).ok()?;
    Some(Rgb::from_u32(val))
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- S3: `line-trim` is an integer key in the same style as the other integers ---

    #[test]
    fn line_trim_defaults_to_zero_and_parses_an_integer() {
        assert_eq!(Config::default().line_trim, 0, "an untouched config must render as today");
        let mut cfg = Config::default();
        cfg.apply_str("line-trim = 2");
        assert_eq!(cfg.line_trim, 2);
    }

    #[test]
    fn line_trim_clamps_out_of_range_and_ignores_garbage() {
        let mut cfg = Config::default();
        cfg.apply_str(&format!("line-trim = {}", MAX_LINE_TRIM + 1));
        assert_eq!(cfg.line_trim, MAX_LINE_TRIM);
        // Same convention as the other integer keys (`window-padding-x`, `font-size`):
        // an unparseable value changes nothing instead of erroring out.
        cfg.apply_str("line-trim = 3");
        cfg.apply_str("line-trim = abc");
        assert_eq!(cfg.line_trim, 3);
        cfg.apply_str("line-trim = -2");
        assert_eq!(cfg.line_trim, 3);
        cfg.apply_str("line-trim =");
        assert_eq!(cfg.line_trim, 3);
    }

    #[test]
    fn format_display_round_trips_line_trim() {
        let mut cfg = Config::default();
        cfg.apply_str("line-trim = 2");
        let text = cfg.format_display();
        assert!(text.contains("line-trim = 2"), "missing line-trim in:\n{text}");
        let mut reloaded = Config::default();
        reloaded.apply_str(&text);
        assert_eq!(reloaded.line_trim, 2);
    }

    #[test]
    fn background_opacity_defaults_to_75_percent_and_parses_float_or_percent() {
        let default = Config::default();
        assert!((default.background_opacity - 0.75).abs() < 1e-5);
        assert_eq!(default.background, Rgb::from_u32(0x000000));
        let mut cfg = Config::default();
        cfg.apply_str("background-opacity = 85%");
        assert!((cfg.background_opacity - 0.85).abs() < 1e-5);
        cfg.apply_str("background-opacity = 0.50");
        assert!((cfg.background_opacity - 0.50).abs() < 1e-5);
        cfg.apply_str("background-opacity = 2.0");
        assert_eq!(cfg.background_opacity, 1.0);
        assert!(cfg.format_display().contains("background-opacity = 1.00"));
    }
}
