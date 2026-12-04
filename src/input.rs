//! Keyboard & mouse input encoder to standard xterm/VT100 escape sequences.

use winit::event::KeyEvent;
use winit::keyboard::{Key, ModifiersState, NamedKey};

use crate::term::TermModes;

/// Compute xterm modifier parameter: 1 + (Shift:1) + (Alt:2) + (Ctrl:4).
fn xterm_mod(mods: ModifiersState) -> u8 {
    let mut m = 1u8;
    if mods.shift_key() {
        m += 1;
    }
    if mods.alt_key() {
        m += 2;
    }
    if mods.control_key() {
        m += 4;
    }
    m
}

/// Translate a `winit` KeyEvent into bytes to write to the PTY.
pub fn encode_key(event: &KeyEvent, mods: ModifiersState, modes: &TermModes) -> Option<Vec<u8>> {
    let ctrl = mods.control_key();
    let alt = mods.alt_key();
    let shift = mods.shift_key();
    let xmod = xterm_mod(mods);

    match &event.logical_key {
        Key::Named(named) => {
            let bytes: Vec<u8> = match named {
                NamedKey::Enter => {
                    if alt {
                        b"\x1b\r".to_vec()
                    } else {
                        b"\r".to_vec()
                    }
                }
                NamedKey::Tab => {
                    if shift {
                        b"\x1b[Z".to_vec()
                    } else {
                        b"\t".to_vec()
                    }
                }
                NamedKey::Backspace => {
                    if ctrl {
                        vec![0x08]
                    } else if alt {
                        vec![0x1b, 0x7f]
                    } else {
                        vec![0x7f]
                    }
                }
                NamedKey::Escape => vec![0x1b],
                NamedKey::Space => {
                    if ctrl {
                        vec![0x00]
                    } else if alt {
                        b"\x1b ".to_vec()
                    } else {
                        b" ".to_vec()
                    }
                }
                NamedKey::ArrowUp => arrow_seq(b'A', xmod, modes.app_cursor),
                NamedKey::ArrowDown => arrow_seq(b'B', xmod, modes.app_cursor),
                NamedKey::ArrowRight => arrow_seq(b'C', xmod, modes.app_cursor),
                NamedKey::ArrowLeft => arrow_seq(b'D', xmod, modes.app_cursor),
                NamedKey::Home => arrow_seq(b'H', xmod, modes.app_cursor),
                NamedKey::End => arrow_seq(b'F', xmod, modes.app_cursor),
                NamedKey::Insert => tilde_seq(2, xmod),
                NamedKey::Delete => tilde_seq(3, xmod),
                NamedKey::PageUp => tilde_seq(5, xmod),
                NamedKey::PageDown => tilde_seq(6, xmod),
                NamedKey::F1 => fn_ss3_or_csi(b'P', xmod),
                NamedKey::F2 => fn_ss3_or_csi(b'Q', xmod),
                NamedKey::F3 => fn_ss3_or_csi(b'R', xmod),
                NamedKey::F4 => fn_ss3_or_csi(b'S', xmod),
                NamedKey::F5 => tilde_seq(15, xmod),
                NamedKey::F6 => tilde_seq(17, xmod),
                NamedKey::F7 => tilde_seq(18, xmod),
                NamedKey::F8 => tilde_seq(19, xmod),
                NamedKey::F9 => tilde_seq(20, xmod),
                NamedKey::F10 => tilde_seq(21, xmod),
                NamedKey::F11 => tilde_seq(23, xmod),
                NamedKey::F12 => tilde_seq(24, xmod),
                _ => return None,
            };
            Some(bytes)
        }
        Key::Character(s) => {
            let mut chars = s.chars();
            if ctrl {
                if let Some(ch) = chars.next() {
                    if let Some(ctrl_byte) = ctrl_char_to_byte(ch) {
                        return if alt {
                            Some(vec![0x1b, ctrl_byte])
                        } else {
                            Some(vec![ctrl_byte])
                        };
                    }
                }
            }

            // Use event.text if available (handles dead keys & shift properly), else s
            let text = event.text.as_deref().unwrap_or(s.as_str());
            if text.is_empty() {
                return None;
            }
            if alt {
                let mut out = Vec::with_capacity(1 + text.len());
                out.push(0x1b);
                out.extend_from_slice(text.as_bytes());
                Some(out)
            } else {
                Some(text.as_bytes().to_vec())
            }
        }
        _ => None,
    }
}

fn arrow_seq(letter: u8, xmod: u8, app_cursor: bool) -> Vec<u8> {
    if xmod > 1 {
        format!("\x1b[1;{}{}", xmod, letter as char).into_bytes()
    } else if app_cursor {
        vec![0x1b, b'O', letter]
    } else {
        vec![0x1b, b'[', letter]
    }
}

fn fn_ss3_or_csi(letter: u8, xmod: u8) -> Vec<u8> {
    if xmod > 1 {
        format!("\x1b[1;{}{}", xmod, letter as char).into_bytes()
    } else {
        vec![0x1b, b'O', letter]
    }
}

fn tilde_seq(code: u8, xmod: u8) -> Vec<u8> {
    if xmod > 1 {
        format!("\x1b[{};{}~", code, xmod).into_bytes()
    } else {
        format!("\x1b[{}~", code).into_bytes()
    }
}

fn ctrl_char_to_byte(c: char) -> Option<u8> {
    let b = match c {
        'a'..='z' => (c as u8) - b'a' + 1,
        'A'..='Z' => (c as u8) - b'A' + 1,
        '@' | ' ' | '2' => 0x00,
        '[' | '3' => 0x1b,
        '\\' | '4' => 0x1c,
        ']' | '5' => 0x1d,
        '^' | '6' => 0x1e,
        '_' | '/' | '7' => 0x1f,
        '?' | '8' => 0x7f,
        _ => return None,
    };
    Some(b)
}

/// Encode SGR mouse event (`\x1b[<btn;col;rowM` or `m`).
pub fn encode_sgr_mouse(button_code: u8, col: usize, row: usize, pressed: bool) -> Vec<u8> {
    let suffix = if pressed { 'M' } else { 'm' };
    format!("\x1b[<{};{};{}{}", button_code, col + 1, row + 1, suffix).into_bytes()
}
