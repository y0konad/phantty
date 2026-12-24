//! Kitty graphics protocol (`ESC _ G <controls>;<base64> ESC \`) support.
//!
//! Handles:
//! - Stateful APC (`ESC _ ... ESC \`) extraction before `vte::Parser` (since `vte` drops APC).
//! - Chunked (`m=1` .. `m=0`) and single-shot base64 payload assembly.
//! - PNG (`f=100`), raw RGBA (`f=32`), and raw RGB (`f=24`) decoding.
//! - Image upload caching by ID (`i=<id>`) for zero-copy `a=p` re-placements.
//! - Source-rectangle cropping (`x`, `y`, `w`, `h`) for viewport scrolling.
//! - Placement & upload deletion (`a=d` with `d=a/A/i/I`).
//! - Protocol capability query (`a=q`).

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use base64::Engine as _;

use super::{
    decode_png, place_image, CellSpan, DecodedImage, ImageBounds, ImagePlacement,
    MAX_IMAGE_MEMORY_BYTES, MAX_IMAGE_PIXELS,
};
use super::parser::OscLimiter;

/// Upper bound on an accumulated base64 Kitty payload (~24 MiB base64 ≈ 18 MiB raw).
const MAX_KITTY_BASE64_BYTES: usize = 24 * 1024 * 1024;

/// Maximum bytes buffered inside a single APC sequence before dropping it safely.
const MAX_APC_BUFFER_BYTES: usize = MAX_KITTY_BASE64_BYTES + 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApcState {
    Ground,
    AfterEsc,
    InApc,
    InApcEsc,
}

/// Piece yielded by `ApcScanner::scan`.
pub enum ApcEvent<'a> {
    Normal(&'a [u8]),
    Kitty(&'a [u8]),
}

/// Zero-overhead-in-common-path scanner that extracts APC sequences (`ESC _ ... ESC \`)
/// out of the PTY byte stream before handing normal bytes to `vte::Parser`.
pub struct ApcScanner {
    state: ApcState,
    buf: Vec<u8>,
    overflow: bool,
    /// Caps OSC payloads before they reach vte's unbounded `osc_raw` buffer.
    osc: OscLimiter,
}

impl Default for ApcScanner {
    fn default() -> Self {
        Self::new()
    }
}

impl ApcScanner {
    pub fn new() -> Self {
        Self {
            state: ApcState::Ground,
            buf: Vec::new(),
            overflow: false,
            osc: OscLimiter::new(),
        }
    }

    pub fn reset(&mut self) {
        self.state = ApcState::Ground;
        self.buf.clear();
        self.overflow = false;
        self.osc.reset();
    }

    /// Scan `bytes`, invoking `on_event` with slices of non-APC terminal data and
    /// Kitty APC bodies (after `ESC _ G`) in exact arrival order.
    ///
    /// Guarantees that all bytes preceding an APC are delivered before the APC event runs,
    /// so cursor position and terminal state are exact at placement time. OSC payloads run
    /// through `OscLimiter` first, so an unterminated string cannot grow vte's buffer.
    pub fn scan<F>(&mut self, bytes: &[u8], mut on_event: F)
    where
        F: FnMut(ApcEvent<'_>),
    {
        let mut osc = std::mem::take(&mut self.osc);
        let mut i = 0;
        let len = bytes.len();

        while i < len {
            match self.state {
                ApcState::Ground => {
                    let start = i;
                    while i < len {
                        // `.position()` auto-vectorizes to SIMD `memchr` on x86_64/aarch64.
                        let Some(rel) = bytes[i..].iter().position(|&b| b == 0x1b) else {
                            i = len;
                            break;
                        };
                        i += rel;
                        match bytes.get(i + 1) {
                            Some(&b'_') => {
                                if i > start {
                                    osc.filter(&bytes[start..i], |kept| {
                                        on_event(ApcEvent::Normal(kept))
                                    });
                                }
                                // The introducer stays in the stream: vte's own state
                                // machine needs the ESC to leave an OSC/DCS, and the
                                // '_' to enter its APC state (closed by the ST below).
                                osc.filter(&bytes[i..i + 2], |kept| {
                                    on_event(ApcEvent::Normal(kept))
                                });
                                self.buf.clear();
                                self.overflow = false;
                                self.state = ApcState::InApc;
                                i += 2;
                                break;
                            }
                            Some(_) => {
                                // ESC followed by something other than '_': normal VT data.
                                i += 1;
                            }
                            None => {
                                // Trailing ESC at end of chunk: hold until next chunk.
                                if i > start {
                                    osc.filter(&bytes[start..i], |kept| {
                                        on_event(ApcEvent::Normal(kept))
                                    });
                                }
                                self.state = ApcState::AfterEsc;
                                i += 1;
                                break;
                            }
                        }
                    }
                    if self.state == ApcState::Ground && i > start {
                        osc.filter(&bytes[start..i], |kept| on_event(ApcEvent::Normal(kept)));
                    }
                }
                ApcState::AfterEsc => {
                    if bytes[i] == b'_' {
                        // The held ESC belongs to the APC introducer.
                        osc.filter(b"\x1b_", |kept| on_event(ApcEvent::Normal(kept)));
                        self.buf.clear();
                        self.overflow = false;
                        self.state = ApcState::InApc;
                        i += 1;
                    } else {
                        // The held ESC was NOT an APC introducer; flush it to VTE first.
                        osc.filter(&[0x1b], |kept| on_event(ApcEvent::Normal(kept)));
                        self.state = ApcState::Ground;
                        // Re-process `bytes[i]` in Ground state.
                    }
                }
                ApcState::InApc => {
                    let start = i;
                    while i < len {
                        let b = bytes[i];
                        if b == 0x1b {
                            if !self.overflow && i > start {
                                self.push_apc_slice(&bytes[start..i]);
                            }
                            self.state = ApcState::InApcEsc;
                            i += 1;
                            break;
                        }
                        if b == 0x18 || b == 0x1a {
                            // CAN / SUB cancels the string per VT spec.
                            self.buf.clear();
                            self.overflow = false;
                            self.state = ApcState::Ground;
                            i += 1;
                            // vte entered APC on the forwarded introducer; give it the
                            // cancel byte too so it leaves that state.
                            osc.filter(&bytes[i - 1..i], |kept| on_event(ApcEvent::Normal(kept)));
                            break;
                        }
                        i += 1;
                    }
                    if self.state == ApcState::InApc && !self.overflow && i > start {
                        self.push_apc_slice(&bytes[start..i]);
                    }
                }
                ApcState::InApcEsc => {
                    let b = bytes[i];
                    i += 1;
                    if b == b'\\' {
                        // ST terminates the APC sequence.
                        if !self.overflow && self.buf.first() == Some(&b'G') {
                            let body = std::mem::take(&mut self.buf);
                            on_event(ApcEvent::Kitty(&body[1..]));
                            self.buf = body;
                        }
                        self.buf.clear();
                        self.overflow = false;
                        self.state = ApcState::Ground;
                        // Keep vte's state machine in sync with the APC it entered.
                        osc.filter(b"\x1b\\", |kept| on_event(ApcEvent::Normal(kept)));
                    } else if b == 0x1b {
                        if !self.overflow {
                            self.push_apc_slice(&[0x1b]);
                        }
                        // Stay in InApcEsc.
                    } else {
                        if !self.overflow {
                            self.push_apc_slice(&[0x1b, b]);
                        }
                        self.state = ApcState::InApc;
                    }
                }
            }
        }

        self.osc = osc;
    }

    fn push_apc_slice(&mut self, slice: &[u8]) {
        if self.buf.len().saturating_add(slice.len()) > MAX_APC_BUFFER_BYTES {
            self.overflow = true;
            self.buf.clear();
        } else {
            self.buf.extend_from_slice(slice);
        }
    }
}

/// Parsed control parameters of a Kitty graphics command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KittyCommand {
    /// Action: `T` (transmit+display), `t` (transmit), `p` (place), `d` (delete), `q` (query).
    pub action: u8,
    /// Image format: `32` (RGBA), `24` (RGB), `100` (PNG).
    pub format: u32,
    /// Transmission medium (`d` = direct).
    pub medium: u8,
    /// Image ID (`i=`).
    pub id: u32,
    /// More chunks follow (`m=1`).
    pub more: bool,
    /// Placement width in cells (`c=`).
    pub cols: Option<usize>,
    /// Placement height in rows (`r=`).
    pub rows: Option<usize>,
    /// Source pixel width for raw RGB/RGBA (`s=`).
    pub src_width: Option<usize>,
    /// Source pixel height for raw RGB/RGBA (`v=`).
    pub src_height: Option<usize>,
    /// Source crop X in pixels (`x=`).
    pub crop_x: usize,
    /// Source crop Y in pixels (`y=`).
    pub crop_y: usize,
    /// Source crop width in pixels (`w=`).
    pub crop_w: Option<usize>,
    /// Source crop height in pixels (`h=`).
    pub crop_h: Option<usize>,
    /// Do not move cursor (`C=1`).
    pub no_move_cursor: bool,
    /// Delete selector (`d=`), defaults to `a`.
    pub delete: u8,
    /// Quietness (`q=0|1|2`).
    pub quiet: u8,
}

impl Default for KittyCommand {
    fn default() -> Self {
        Self {
            action: b't',
            format: 32,
            medium: b'd',
            id: 0,
            more: false,
            cols: None,
            rows: None,
            src_width: None,
            src_height: None,
            crop_x: 0,
            crop_y: 0,
            crop_w: None,
            crop_h: None,
            no_move_cursor: false,
            delete: b'a',
            quiet: 0,
        }
    }
}

/// Parse `<controls>[;<payload>]` from the bytes following `ESC _ G`.
pub fn parse_kitty_command(body: &[u8]) -> (KittyCommand, &[u8]) {
    let (controls, payload) = match body.iter().position(|&b| b == b';') {
        Some(idx) => (&body[..idx], &body[idx + 1..]),
        None => (body, &[][..]),
    };

    let mut cmd = KittyCommand::default();
    if let Ok(ctrl_str) = std::str::from_utf8(controls) {
        for pair in ctrl_str.split(',') {
            let Some((k, v)) = pair.split_once('=') else {
                continue;
            };
            match k {
                "a" => {
                    if let Some(&b) = v.as_bytes().first() {
                        cmd.action = b;
                    }
                }
                "f" => {
                    if let Ok(n) = v.parse::<u32>() {
                        cmd.format = n;
                    }
                }
                "t" => {
                    if let Some(&b) = v.as_bytes().first() {
                        cmd.medium = b;
                    }
                }
                "i" => {
                    if let Ok(n) = v.parse::<u32>() {
                        cmd.id = n;
                    }
                }
                "m" => {
                    cmd.more = v == "1";
                }
                "c" => {
                    if let Ok(n) = v.parse::<usize>() {
                        if n > 0 {
                            cmd.cols = Some(n);
                        }
                    }
                }
                "r" => {
                    if let Ok(n) = v.parse::<usize>() {
                        if n > 0 {
                            cmd.rows = Some(n);
                        }
                    }
                }
                "s" => {
                    if let Ok(n) = v.parse::<usize>() {
                        if n > 0 {
                            cmd.src_width = Some(n);
                        }
                    }
                }
                "v" => {
                    if let Ok(n) = v.parse::<usize>() {
                        if n > 0 {
                            cmd.src_height = Some(n);
                        }
                    }
                }
                "x" => {
                    if let Ok(n) = v.parse::<usize>() {
                        cmd.crop_x = n;
                    }
                }
                "y" => {
                    if let Ok(n) = v.parse::<usize>() {
                        cmd.crop_y = n;
                    }
                }
                "w" => {
                    if let Ok(n) = v.parse::<usize>() {
                        if n > 0 {
                            cmd.crop_w = Some(n);
                        }
                    }
                }
                "h" => {
                    if let Ok(n) = v.parse::<usize>() {
                        if n > 0 {
                            cmd.crop_h = Some(n);
                        }
                    }
                }
                "C" => {
                    cmd.no_move_cursor = v == "1";
                }
                "d" => {
                    if let Some(&b) = v.as_bytes().first() {
                        cmd.delete = b;
                    }
                }
                "q" => {
                    if let Ok(n) = v.parse::<u8>() {
                        cmd.quiet = n;
                    }
                }
                _ => {}
            }
        }
    }

    (cmd, payload)
}

/// Decoded image cached in the Kitty upload store for zero-copy `a=p` reuse.
#[derive(Debug, Clone)]
pub struct KittyUploadedImage {
    pub width: usize,
    pub height: usize,
    pub rgba: Arc<Vec<u8>>,
}

impl KittyUploadedImage {
    fn memory_bytes(&self) -> usize {
        self.rgba.len() + std::mem::size_of::<Self>()
    }
}

/// In-progress multi-chunk (`m=1`) Kitty image upload.
struct KittyChunkBuilder {
    cmd: KittyCommand,
    cursor_row: usize,
    cursor_col: usize,
    base64_buf: Vec<u8>,
    overflow: bool,
}

/// Bounded store of uploaded Kitty images plus in-progress chunk assembly.
pub struct KittyStore {
    uploads: HashMap<u32, KittyUploadedImage>,
    order: VecDeque<u32>,
    memory_bytes: usize,
    memory_limit: usize,
    pending_chunk: Option<KittyChunkBuilder>,
}

impl Default for KittyStore {
    fn default() -> Self {
        Self::new()
    }
}

impl KittyStore {
    pub fn new() -> Self {
        Self {
            uploads: HashMap::new(),
            order: VecDeque::new(),
            memory_bytes: 0,
            memory_limit: MAX_IMAGE_MEMORY_BYTES,
            pending_chunk: None,
        }
    }

    pub fn clear(&mut self) {
        self.uploads.clear();
        self.order.clear();
        self.memory_bytes = 0;
        self.pending_chunk = None;
    }

    pub fn remove_upload(&mut self, id: u32) {
        self.pending_chunk = None;
        if let Some(removed) = self.uploads.remove(&id) {
            self.memory_bytes = self.memory_bytes.saturating_sub(removed.memory_bytes());
            self.order.retain(|&existing| existing != id);
        }
    }

    /// Look up an upload for placement. Any command that is not an upload chunk ends a
    /// pending chunked upload, so this read discards it instead of letting a later chunk
    /// complete it with the wrong command.
    pub fn get(&mut self, id: u32) -> Option<&KittyUploadedImage> {
        self.pending_chunk = None;
        self.uploads.get(&id)
    }

    pub fn insert_upload(&mut self, id: u32, image: KittyUploadedImage) {
        if id == 0 {
            return;
        }
        let cost = image.memory_bytes();
        if cost > self.memory_limit {
            return;
        }
        self.remove_upload(id);
        self.memory_bytes += cost;
        self.uploads.insert(id, image);
        self.order.push_back(id);
        while self.memory_bytes > self.memory_limit {
            let Some(oldest_id) = self.order.pop_front() else {
                self.memory_bytes = 0;
                break;
            };
            if let Some(removed) = self.uploads.remove(&oldest_id) {
                self.memory_bytes = self.memory_bytes.saturating_sub(removed.memory_bytes());
            }
        }
    }

    /// Feed a chunked or single-shot transmit command. Returns `Some((cmd, cursor_row, cursor_col, payload))`
    /// once the final chunk (`m=0`) completes, or `None` while still accumulating `m=1` chunks.
    ///
    /// A chunk continues the pending upload only when it repeats no image id or the same
    /// id; a command for a different image discards the pending chunk rather than
    /// completing it with the wrong command.
    pub fn accumulate_transmit(
        &mut self,
        cmd: KittyCommand,
        payload: &[u8],
        cursor_row: usize,
        cursor_col: usize,
    ) -> Option<(KittyCommand, usize, usize, Vec<u8>)> {
        if let Some(mut builder) = self.pending_chunk.take() {
            if cmd.id == 0 || cmd.id == builder.cmd.id {
                if !builder.overflow {
                    if builder.base64_buf.len().saturating_add(payload.len()) > MAX_KITTY_BASE64_BYTES
                    {
                        builder.overflow = true;
                        builder.base64_buf.clear();
                    } else {
                        builder.base64_buf.extend_from_slice(payload);
                    }
                }
                if cmd.more {
                    self.pending_chunk = Some(builder);
                    return None;
                }
                if builder.overflow {
                    return None;
                }
                return Some((
                    builder.cmd,
                    builder.cursor_row,
                    builder.cursor_col,
                    builder.base64_buf,
                ));
            }
            // Different image id: the pending chunk is gone, handle `cmd` on its own.
        }
        if cmd.more {
            let mut base64_buf = Vec::new();
            let overflow = if payload.len() > MAX_KITTY_BASE64_BYTES {
                true
            } else {
                base64_buf.extend_from_slice(payload);
                false
            };
            self.pending_chunk = Some(KittyChunkBuilder {
                cmd,
                cursor_row,
                cursor_col,
                base64_buf,
                overflow,
            });
            None
        } else if payload.len() > MAX_KITTY_BASE64_BYTES {
            None
        } else {
            Some((cmd, cursor_row, cursor_col, payload.to_vec()))
        }
    }
}

/// Decode a Kitty image payload according to `cmd.format`.
pub fn decode_kitty_payload(cmd: &KittyCommand, base64_payload: &[u8]) -> Option<KittyUploadedImage> {
    if cmd.medium != b'd' {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(base64_payload)
        .ok()?;
    if bytes.is_empty() {
        return None;
    }
    match cmd.format {
        100 => {
            let (width, height, rgba) = decode_png(&bytes)?;
            Some(KittyUploadedImage {
                width,
                height,
                rgba: Arc::new(rgba),
            })
        }
        32 => {
            let width = cmd.src_width?;
            let height = cmd.src_height?;
            let pixels = width.checked_mul(height)?;
            if pixels == 0 || pixels > MAX_IMAGE_PIXELS {
                return None;
            }
            let expected = pixels.checked_mul(4)?;
            if bytes.len() < expected {
                return None;
            }
            Some(KittyUploadedImage {
                width,
                height,
                rgba: Arc::new(bytes[..expected].to_vec()),
            })
        }
        24 => {
            let width = cmd.src_width?;
            let height = cmd.src_height?;
            let pixels = width.checked_mul(height)?;
            if pixels == 0 || pixels > MAX_IMAGE_PIXELS {
                return None;
            }
            let expected = pixels.checked_mul(3)?;
            if bytes.len() < expected {
                return None;
            }
            let mut rgba = Vec::with_capacity(pixels.checked_mul(4)?);
            for rgb in bytes[..expected].chunks_exact(3) {
                rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
            Some(KittyUploadedImage {
                width,
                height,
                rgba: Arc::new(rgba),
            })
        }
        _ => None,
    }
}

/// Build a `DecodedImage` for a Kitty placement, including optional `x, y, w, h` cropping.
pub fn build_kitty_decoded_image(
    uploaded: &KittyUploadedImage,
    cmd: &KittyCommand,
    bounds: ImageBounds,
) -> Option<DecodedImage> {
    if bounds.cell_width == 0 || bounds.cell_height == 0 || uploaded.width == 0 || uploaded.height == 0 {
        return None;
    }

    let src_x = cmd.crop_x.min(uploaded.width.saturating_sub(1));
    let src_y = cmd.crop_y.min(uploaded.height.saturating_sub(1));
    let avail_w = uploaded.width.saturating_sub(src_x);
    let avail_h = uploaded.height.saturating_sub(src_y);
    let src_w = cmd.crop_w.unwrap_or(avail_w).min(avail_w);
    let src_h = cmd.crop_h.unwrap_or(avail_h).min(avail_h);
    if src_w == 0 || src_h == 0 {
        return None;
    }

    let source_rect = if src_x == 0 && src_y == 0 && src_w == uploaded.width && src_h == uploaded.height {
        None
    } else {
        Some((src_x, src_y, src_w, src_h))
    };

    let placement = match (cmd.cols, cmd.rows) {
        (Some(c), Some(r)) => {
            let cols = c.max(1).min(bounds.grid_cols.max(1));
            let rows = r.max(1).min(bounds.grid_rows.max(1));
            let target_width = cols.saturating_mul(bounds.cell_width);
            let target_height = rows.saturating_mul(bounds.cell_height);
            if target_width == 0
                || target_height == 0
                || target_width.saturating_mul(target_height) > MAX_IMAGE_PIXELS
            {
                return None;
            }
            ImagePlacement {
                cols,
                rows,
                target_width,
                target_height,
                offset_x: 0,
                offset_y: 0,
            }
        }
        (c, r) => place_image(
            src_w,
            src_h,
            c.map(CellSpan::Cells).unwrap_or(CellSpan::Auto),
            r.map(CellSpan::Cells).unwrap_or(CellSpan::Auto),
            true,
            bounds,
        )?,
    };

    Some(DecodedImage {
        width: uploaded.width,
        height: uploaded.height,
        rgba: Arc::clone(&uploaded.rgba),
        placement,
        source_rect,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::cell::Rgb;
    use crate::term::{CursorStyle, Terminal};

    fn make_png(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, width, height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(rgba).unwrap();
        }
        out
    }

    fn test_term() -> Terminal {
        let mut t = Terminal::new(
            80,
            24,
            1000,
            CursorStyle::Block,
            Rgb::new(255, 255, 255),
            Rgb::new(0, 0, 0),
        );
        t.set_pixel_metrics(8, 16, 640, 384);
        t
    }

    #[test]
    fn kitty_single_shot_png_upload_and_place_without_moving_cursor() {
        let mut t = test_term();
        let png_bytes = make_png(2, 2, &[255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 255]);
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
        let seq = format!("\x1b[?1049h\x1b[4;6H\x1b_Ga=T,f=100,q=2,C=1,c=10,r=5,i=42;{}\x1b\\", b64);
        t.process_bytes(seq.as_bytes());

        assert_eq!(t.cursor.row, 3, "C=1 must not move cursor row");
        assert_eq!(t.cursor.col, 5, "C=1 must not move cursor col");
        assert_eq!(t.images().len(), 1);
        let img = &t.images()[0];
        assert_eq!(img.kitty_id, Some(42));
        assert_eq!(img.line, 3);
        assert_eq!(img.col, 5);
        assert!(img.alt_screen);
        assert_eq!(img.pixels.placement.cols, 10);
        assert_eq!(img.pixels.placement.rows, 5);
        assert_eq!(img.pixels.placement.target_width, 80);
        assert_eq!(img.pixels.placement.target_height, 80);
        assert!(t.take_pty_responses().is_empty(), "q=2 must stay silent");
    }

    #[test]
    fn kitty_chunked_upload_and_split_escape_boundaries() {
        let mut t = test_term();
        let png_bytes = make_png(2, 2, &[[10, 20, 30, 255]; 4].concat());
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
        let mid = b64.len() / 2;
        let seq = format!(
            "\x1b[2;3H\x1b_Ga=T,f=100,q=2,C=1,c=6,r=3,i=99,m=1;{}\x1b\\\x1b_Gm=0;{}\x1b\\OK",
            &b64[..mid],
            &b64[mid..]
        );
        // Feed 1 byte at a time to stress every ESC / '_' / ST split boundary.
        for b in seq.as_bytes() {
            t.process_bytes(&[*b]);
        }

        assert_eq!(t.images().len(), 1);
        assert_eq!(t.images()[0].kitty_id, Some(99));
        assert_eq!(t.images()[0].line, 1);
        assert_eq!(t.images()[0].col, 2);
        // Trailing "OK" must have been parsed by VTE after the APC.
        assert_eq!(t.grid[1].cells[2].c(), 'O');
        assert_eq!(t.grid[1].cells[3].c(), 'K');
    }

    #[test]
    fn kitty_delete_placements_keep_uploads_and_re_place_with_crop() {
        let mut t = test_term();
        let png_bytes = make_png(2, 4, &[[255, 0, 0, 255]; 8].concat());
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
        let upload = format!("\x1b[?1049h\x1b[1;1H\x1b_Ga=T,f=100,q=2,C=1,c=8,r=4,i=7;{}\x1b\\", b64);
        t.process_bytes(upload.as_bytes());
        assert_eq!(t.images().len(), 1);

        // Delete placements only (`d=a`), keep upload.
        t.process_bytes(b"\x1b_Ga=d,d=a,q=2\x1b\\");
        assert!(t.images().is_empty());

        // Re-place with vertical crop (`y=2,h=2,r=2`) at row 3, col 1.
        t.process_bytes(b"\x1b[3;1H\x1b_Ga=p,q=2,i=7,c=8,r=2,y=2,h=2,C=1\x1b\\");
        assert_eq!(t.images().len(), 1);
        let img = &t.images()[0];
        assert_eq!(img.line, 2);
        assert_eq!(img.col, 0);
        assert_eq!(img.pixels.placement.rows, 2);
        assert_eq!(img.pixels.source_rect, Some((0, 2, 2, 2)));

        // Delete image and free upload (`d=I,i=7`).
        t.process_bytes(b"\x1b_Ga=d,d=I,i=7,q=2\x1b\\");
        assert!(t.images().is_empty());

        // Subsequent `a=p` on freed ID does nothing.
        t.process_bytes(b"\x1b_Ga=p,q=2,i=7,c=8,r=2,C=1\x1b\\");
        assert!(t.images().is_empty());
    }

    #[test]
    fn kitty_query_responds_ok() {
        let mut t = test_term();
        t.process_bytes(b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\");
        assert_eq!(t.take_pty_responses(), b"\x1b_Gi=31;OK\x1b\\");
    }

    #[test]
    fn reentering_alt_screen_clears_stale_alt_screen_images() {
        let mut t = test_term();
        let png_bytes = make_png(2, 2, &[[255, 0, 0, 255]; 4].concat());
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
        let seq = format!("\x1b[?1049h\x1b[1;1H\x1b_Ga=T,f=100,q=2,C=1,c=4,r=2,i=5;{}\x1b\\", b64);
        t.process_bytes(seq.as_bytes());
        assert_eq!(t.images().len(), 1);
        // Simulate abnormal app exit without a=d, then a fresh app entering alt-screen.
        t.process_bytes(b"\x1b[?1049l\x1b[?1049h");
        assert!(t.images().is_empty(), "stale alt-screen placements must be purged on fresh entry");
    }

    #[test]
    fn scrollback_eviction_shifts_primary_image_anchors() {
        let mut t = Terminal::new(
            20,
            4,
            3, // tiny scrollback limit to trigger eviction quickly
            CursorStyle::Block,
            Rgb::new(255, 255, 255),
            Rgb::new(0, 0, 0),
        );
        t.set_pixel_metrics(8, 16, 160, 64);
        let png_bytes = make_png(2, 2, &[[0, 255, 0, 255]; 4].concat());
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
        // Put image at row 2 (absolute line 2).
        let seq = format!("\x1b[3;1H\x1b_Ga=T,f=100,q=2,C=1,c=2,r=1,i=8;{}\x1b\\", b64);
        t.process_bytes(seq.as_bytes());
        assert_eq!(t.images()[0].line, 2);
        // Scroll 4 lines: first 3 fill scrollback (line stays 2), 4th evicts oldest scrollback line (line shifts to 1).
        t.process_bytes(b"\x1b[4;1H\n\n\n\n");
        assert_eq!(t.images().len(), 1);
        assert_eq!(t.images()[0].line, 1, "scrollback eviction must shift primary image anchor");
    }

    #[test]
    fn clear_screen_and_scrollback_clears_or_shifts_images() {
        let mut t = test_term();
        let png_bytes = make_png(2, 2, &[[0, 0, 255, 255]; 4].concat());
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
        // Place image on row 0, then push 30 lines so it moves into scrollback.
        let seq = format!("\x1b[1;1H\x1b_Ga=T,f=100,q=2,C=1,c=2,r=1,i=11;{}\x1b\\", b64);
        t.process_bytes(seq.as_bytes());
        t.process_bytes(&b"\n".repeat(30));
        let sb_len = t.scrollback.len();
        assert!(sb_len > 0);
        // Place a second image on the visible screen (line = sb_len).
        let seq2 = format!("\x1b[1;1H\x1b_Ga=T,f=100,q=2,C=1,c=2,r=1,i=12;{}\x1b\\", b64);
        t.process_bytes(seq2.as_bytes());
        assert_eq!(t.images().len(), 2);

        // ED 2 clears only the visible image (i=12), keeping the scrollback image (i=11).
        t.process_bytes(b"\x1b[2J");
        assert_eq!(t.images().len(), 1);
        assert_eq!(t.images()[0].kitty_id, Some(11));

        // ED 3 clears scrollback and drops the scrollback image too.
        t.process_bytes(b"\x1b[3J");
        assert!(t.images().is_empty());
    }

    // --- S5: a chunked upload belongs to one image id ---

    #[test]
    fn a_chunk_for_another_image_discards_the_pending_chunk() {
        let mut t = test_term();
        let png_bytes = make_png(2, 2, &[[255, 0, 0, 255]; 4].concat());
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
        let mid = b64.len() / 2;
        let seq = format!(
            "\x1b[1;1H\x1b_Ga=T,f=100,q=2,C=1,c=2,r=1,i=1,m=1;{}\x1b\\\x1b_Ga=T,f=100,q=2,C=1,c=2,r=1,i=2,m=0;{}\x1b\\",
            &b64[..mid],
            &b64[mid..]
        );
        t.process_bytes(seq.as_bytes());

        assert!(
            t.images().is_empty(),
            "a chunk for another image id must not complete the pending upload"
        );
    }

    #[test]
    fn a_non_upload_command_discards_the_pending_chunk() {
        let mut t = test_term();
        let png_bytes = make_png(2, 2, &[[0, 255, 0, 255]; 4].concat());
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
        let mid = b64.len() / 2;
        // Half an upload, a placement (not an upload), then the other half with no id.
        let seq = format!(
            "\x1b[1;1H\x1b_Ga=T,f=100,q=2,C=1,c=2,r=1,i=1,m=1;{}\x1b\\\x1b_Ga=p,i=1,q=2\x1b\\\x1b_Gm=0;{}\x1b\\",
            &b64[..mid],
            &b64[mid..]
        );
        t.process_bytes(seq.as_bytes());

        assert!(
            t.images().is_empty(),
            "a non-upload command must discard the pending chunk"
        );
    }

    // --- S6: the APC scanner keeps vte's state machine in sync ---

    #[test]
    fn an_apc_after_an_unterminated_osc_does_not_swallow_its_esc() {
        let mut t = test_term();
        // The OSC is never terminated before the APC: vte needs the ESC to leave it.
        t.process_bytes(b"\x1b]0;hello\x1b_Ga=q,i=31,s=1,v=1,t=d,f=24;AAAA\x1b\\X");

        assert_eq!(t.title, "hello", "the OSC is dispatched when the APC starts");
        assert_eq!(t.grid[0].cells[0].c(), 'X', "parsing resumes after the APC");
    }
}

