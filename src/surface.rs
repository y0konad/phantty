//! Framebuffer presenter with native Wayland `wl_shm::Format::Argb8888` alpha support
//! (so Phantty renders true background translucency with 100%-opaque glyphs/images and
//! zero GPU driver overhead) plus an automatic `softbuffer` fallback for X11.

use std::fs::File;
use std::num::NonZeroU32;
use std::os::fd::{AsFd, AsRawFd, FromRawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use memmap2::MmapMut;
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use softbuffer::{Context as SbContext, Surface as SbSurface};
use wayland_client::backend::{Backend, ObjectId};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{wl_buffer, wl_registry, wl_shm, wl_shm_pool, wl_surface};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use winit::window::Window;

struct WlState;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for WlState {
    fn event(
        _: &mut WlState,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<WlState>,
    ) {
    }
}

impl Dispatch<wl_shm::WlShm, ()> for WlState {
    fn event(
        _: &mut WlState,
        _: &wl_shm::WlShm,
        _: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<WlState>,
    ) {
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for WlState {
    fn event(
        _: &mut WlState,
        _: &wl_shm_pool::WlShmPool,
        _: wl_shm_pool::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<WlState>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, Arc<AtomicBool>> for WlState {
    fn event(
        _: &mut WlState,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        released: &Arc<AtomicBool>,
        _: &Connection,
        _: &QueueHandle<WlState>,
    ) {
        if let wl_buffer::Event::Release = event {
            released.store(true, Ordering::Release);
        }
    }
}

fn create_memfd() -> Result<File, String> {
    let name = c"phantty-shm";
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(format!(
            "memfd_create failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Pool bytes needed for a `width` x `height` ARGB buffer, rounded up to a page.
///
/// A `wl_shm_pool` only has to be large enough for the buffer created from it, so
/// the pool is sized exactly instead of rounding up to a power of two: at
/// 1920x1080 that is 8,294,400 bytes instead of 16 MiB, per buffer.
fn pool_size_for(width: i32, height: i32) -> i32 {
    const PAGE: u64 = 4096;
    let bytes = (width as u64)
        .saturating_mul(height as u64)
        .saturating_mul(4)
        .max(PAGE);
    let aligned = bytes.div_ceil(PAGE).saturating_mul(PAGE);
    aligned.min(i32::MAX as u64) as i32
}

/// Reclaim a `wl_shm_pool` when a window shrinks by at least this much, so
/// maximizing and tiling back down returns megabytes of shm RAM to the OS.
const SHRINK_RECLAIM_BYTES: i32 = 1024 * 1024;

struct ArgbBuffer {
    qh: QueueHandle<WlState>,
    file: File,
    map: MmapMut,
    pool: wl_shm_pool::WlShmPool,
    pool_size: i32,
    buffer: wl_buffer::WlBuffer,
    width: i32,
    height: i32,
    released: Arc<AtomicBool>,
    /// True after creation or a dimension change until a full frame has been
    /// drawn into this specific buffer, preventing partial-damage stride artifacts.
    needs_full_repaint: bool,
}

impl ArgbBuffer {
    fn new(
        shm: &wl_shm::WlShm,
        width: i32,
        height: i32,
        qh: &QueueHandle<WlState>,
    ) -> Result<Self, String> {
        let pool_size = pool_size_for(width, height);
        let file = create_memfd()?;
        file.set_len(pool_size as u64)
            .map_err(|e| format!("memfd set_len failed: {e}"))?;
        let map = unsafe { MmapMut::map_mut(file.as_raw_fd()) }
            .map_err(|e| format!("mmap failed: {e}"))?;
        let pool = shm.create_pool(file.as_fd(), pool_size, qh, ());
        let released = Arc::new(AtomicBool::new(true));
        let buffer = pool.create_buffer(
            0,
            width,
            height,
            width * 4,
            wl_shm::Format::Argb8888,
            qh,
            Arc::clone(&released),
        );
        Ok(Self {
            qh: qh.clone(),
            file,
            map,
            pool,
            pool_size,
            buffer,
            width,
            height,
            released,
            needs_full_repaint: true,
        })
    }

    fn resize(&mut self, shm: &wl_shm::WlShm, width: i32, height: i32) -> Result<(), String> {
        if self.width == width && self.height == height {
            return Ok(());
        }
        let needed = pool_size_for(width, height);
        // `wl_shm_pool.resize` can only grow; when the window shrank significantly,
        // rebuild the memfd + pool so freed RAM actually returns to the OS.
        if self.pool_size.saturating_sub(needed) >= SHRINK_RECLAIM_BYTES {
            let fresh = Self::new(shm, width, height, &self.qh)?;
            *self = fresh;
            return Ok(());
        }
        self.buffer.destroy();
        if needed > self.pool_size {
            self.file
                .set_len(needed as u64)
                .map_err(|e| format!("memfd resize failed: {e}"))?;
            self.pool.resize(needed);
            self.pool_size = needed;
            self.map = unsafe { MmapMut::map_mut(self.file.as_raw_fd()) }
                .map_err(|e| format!("mmap resize failed: {e}"))?;
        }
        self.buffer = self.pool.create_buffer(
            0,
            width,
            height,
            width * 4,
            wl_shm::Format::Argb8888,
            &self.qh,
            Arc::clone(&self.released),
        );
        self.width = width;
        self.height = height;
        self.needs_full_repaint = true;
        Ok(())
    }

    fn pixels_mut(&mut self) -> &mut [u32] {
        let len = (self.width as usize).saturating_mul(self.height as usize);
        let byte_len = len * 4;
        assert!(byte_len <= self.map.len());
        unsafe { std::slice::from_raw_parts_mut(self.map.as_mut_ptr() as *mut u32, len) }
    }
}

impl Drop for ArgbBuffer {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
    }
}

pub struct WaylandArgbSurface {
    buffers: Option<(ArgbBuffer, ArgbBuffer)>,
    wl_surface: Option<wl_surface::WlSurface>,
    shm: wl_shm::WlShm,
    event_queue: EventQueue<WlState>,
    qh: QueueHandle<WlState>,
    conn: Option<Connection>,
    width: i32,
    height: i32,
    // Must be dropped LAST because `conn` and `wl_surface` borrow its foreign handles.
    _window: Arc<Window>,
}

impl WaylandArgbSurface {
    fn try_new(window: Arc<Window>) -> Result<Self, String> {
        let raw_disp = window
            .display_handle()
            .map_err(|e| e.to_string())?
            .as_raw();
        let RawDisplayHandle::Wayland(wd) = raw_disp else {
            return Err("not a Wayland display".to_string());
        };
        let raw_win = window.window_handle().map_err(|e| e.to_string())?.as_raw();
        let RawWindowHandle::Wayland(ww) = raw_win else {
            return Err("not a Wayland window".to_string());
        };

        let backend = unsafe { Backend::from_foreign_display(wd.display.as_ptr().cast()) };
        let conn = Connection::from_backend(backend);
        let (globals, event_queue) =
            registry_queue_init::<WlState>(&conn).map_err(|e| format!("wl registry: {e}"))?;
        let qh = event_queue.handle();
        let shm: wl_shm::WlShm = globals
            .bind(&qh, 1..=1, ())
            .map_err(|e| format!("wl_shm bind: {e}"))?;
        let obj_id = unsafe {
            ObjectId::from_ptr(wl_surface::WlSurface::interface(), ww.surface.as_ptr().cast())
        }
        .map_err(|e| format!("wl_surface id: {e}"))?;
        let wl_surface = wl_surface::WlSurface::from_id(&conn, obj_id)
            .map_err(|e| format!("wl_surface proxy: {e}"))?;
        wl_surface.set_opaque_region(None);

        let sz = window.inner_size();
        Ok(Self {
            buffers: None,
            wl_surface: Some(wl_surface),
            shm,
            event_queue,
            qh,
            conn: Some(conn),
            width: sz.width.max(1) as i32,
            height: sz.height.max(1) as i32,
            _window: window,
        })
    }

    fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.width = width.min(i32::MAX as u32) as i32;
        self.height = height.min(i32::MAX as u32) as i32;
    }

    /// Drain already-queued Wayland events and perform a strictly non-blocking
    /// socket read when bytes are waiting, so `wl_buffer.release` is picked up
    /// immediately even if `winit` has not polled the Wayland fd yet.
    fn pump_wayland_nonblocking(&mut self) {
        let _ = self.event_queue.dispatch_pending(&mut WlState);
        if let Some(guard) = self.event_queue.prepare_read() {
            let mut pfd = libc::pollfd {
                fd: guard.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let readable = unsafe { libc::poll(&mut pfd, 1, 0) } > 0 && (pfd.revents & libc::POLLIN) != 0;
            if readable {
                let _ = guard.read();
            } else {
                drop(guard);
            }
            let _ = self.event_queue.dispatch_pending(&mut WlState);
        }
    }

    /// Draws one frame into the back buffer and commits it. Returns `false` when
    /// the compositor has not released the back buffer yet: the caller must retry
    /// later instead of blocking the event loop on a synchronous roundtrip.
    fn present_with<F>(&mut self, draw: F) -> bool
    where
        F: FnOnce(&mut [u32], usize, usize, bool) -> Vec<(i32, i32, i32, i32)>,
    {
        let w = self.width;
        let h = self.height;
        if w <= 0 || h <= 0 {
            return true;
        }
        self.pump_wayland_nonblocking();

        if self.buffers.is_none() {
            if let (Ok(b1), Ok(b2)) = (
                ArgbBuffer::new(&self.shm, w, h, &self.qh),
                ArgbBuffer::new(&self.shm, w, h, &self.qh),
            ) {
                self.buffers = Some((b1, b2));
            } else {
                return true;
            }
        }

        // Non-blocking pacing: if the compositor has not released the back buffer,
        // drop this frame and let the caller schedule a retry. A synchronous
        // roundtrip here would stall the UI thread under output floods.
        let back_ready = self
            .buffers
            .as_ref()
            .is_some_and(|(_, back)| back.released.load(Ordering::Acquire));
        if !back_ready {
            self.pump_wayland_nonblocking();
            let still_busy = self
                .buffers
                .as_ref()
                .is_some_and(|(_, back)| !back.released.load(Ordering::Acquire));
            if still_busy {
                return false;
            }
        }

        let Some((front, back)) = &mut self.buffers else {
            return true;
        };
        if back.resize(&self.shm, w, h).is_err() {
            return true;
        }
        let back_invalidated = back.needs_full_repaint;
        let rects = draw(back.pixels_mut(), w as usize, h as usize, back_invalidated);
        if rects.is_empty() {
            return true;
        }
        back.needs_full_repaint = false;

        std::mem::swap(front, back);
        front.released.store(false, Ordering::Release);
        if let Some(ref surface) = self.wl_surface {
            // The opaque region is set once at creation (the whole window is
            // translucent); re-sending it every frame was a redundant request.
            surface.attach(Some(&front.buffer), 0, 0);
            if surface.version() >= 4 {
                for (x, y, rw, rh) in &rects {
                    surface.damage_buffer(*x, *y, *rw, *rh);
                }
            } else {
                surface.damage(0, 0, i32::MAX, i32::MAX);
            }
            surface.commit();
        }
        if let Some(ref conn) = self.conn {
            let _ = conn.flush();
        }
        true
    }
}

impl Drop for WaylandArgbSurface {
    fn drop(&mut self) {
        self.buffers = None;
        self.wl_surface = None;
        self.conn = None;
    }
}

pub enum PresentSurface {
    WaylandArgb(Box<WaylandArgbSurface>),
    Soft {
        _context: SbContext<Arc<Window>>,
        surface: SbSurface<Arc<Window>, Arc<Window>>,
    },
}

impl PresentSurface {
    pub fn new(window: Arc<Window>) -> Result<Self, String> {
        if let Ok(wl) = WaylandArgbSurface::try_new(Arc::clone(&window)) {
            return Ok(Self::WaylandArgb(Box::new(wl)));
        }
        let context = SbContext::new(Arc::clone(&window))
            .map_err(|e| format!("Failed to create softbuffer context: {e}"))?;
        let mut surface = SbSurface::new(&context, Arc::clone(&window))
            .map_err(|e| format!("Failed to create softbuffer surface: {e}"))?;
        let sz = window.inner_size();
        if let (Some(w), Some(h)) = (NonZeroU32::new(sz.width), NonZeroU32::new(sz.height)) {
            let _ = surface.resize(w, h);
        }
        Ok(Self::Soft {
            _context: context,
            surface,
        })
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        match self {
            Self::WaylandArgb(wl) => wl.resize(width, height),
            Self::Soft { surface, .. } => {
                if let (Some(w), Some(h)) = (NonZeroU32::new(width), NonZeroU32::new(height)) {
                    let _ = surface.resize(w, h);
                }
            }
        }
    }

    pub fn present_with<F>(&mut self, width: usize, height: usize, draw: F) -> bool
    where
        F: FnOnce(&mut [u32], usize, usize, bool) -> Vec<(i32, i32, i32, i32)>,
    {
        match self {
            Self::WaylandArgb(wl) => wl.present_with(draw),
            Self::Soft { surface, .. } => {
                if let Ok(mut buffer) = surface.buffer_mut() {
                    let rects = draw(&mut buffer, width, height, false);
                    if !rects.is_empty() {
                        let _ = buffer.present();
                    }
                }
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::pool_size_for;

    #[test]
    fn pool_is_sized_exactly_to_the_page_instead_of_a_power_of_two() {
        // 1920x1080 ARGB is already a whole number of pages: the old
        // next_power_of_two rounded it up to 16 MiB.
        assert_eq!(pool_size_for(1920, 1080), 8_294_400);
        assert_eq!(pool_size_for(960, 600), 2_306_048);
        assert_eq!(pool_size_for(100, 100), 40_960);
        // Never below one page, and always a whole number of pages.
        assert_eq!(pool_size_for(1, 1), 4096);
        assert_eq!(pool_size_for(0, 0), 4096);
        for (w, h) in [(1, 1), (3, 7), (960, 600), (1280, 720), (1920, 1080), (3440, 1440)] {
            let p = pool_size_for(w, h) as u64;
            assert_eq!(p % 4096, 0);
            assert!(p >= (w as u64) * (h as u64) * 4);
        }
    }
}
