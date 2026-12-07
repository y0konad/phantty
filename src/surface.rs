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

fn pool_size_for(width: i32, height: i32) -> i32 {
    let bytes = (width as u64)
        .saturating_mul(height as u64)
        .saturating_mul(4)
        .max(4096);
    bytes.next_power_of_two().min(i32::MAX as u64) as i32
}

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
        })
    }

    fn resize(&mut self, width: i32, height: i32) -> Result<(), String> {
        if self.width == width && self.height == height {
            return Ok(());
        }
        self.buffer.destroy();
        let needed = pool_size_for(width, height);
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

    fn present_with<F>(&mut self, draw: F)
    where
        F: FnOnce(&mut [u32], usize, usize),
    {
        let w = self.width;
        let h = self.height;
        if w <= 0 || h <= 0 {
            return;
        }
        let _ = self.event_queue.dispatch_pending(&mut WlState);

        if self.buffers.is_none() {
            if let (Ok(b1), Ok(b2)) = (
                ArgbBuffer::new(&self.shm, w, h, &self.qh),
                ArgbBuffer::new(&self.shm, w, h, &self.qh),
            ) {
                self.buffers = Some((b1, b2));
            } else {
                return;
            }
        }

        let Some((front, back)) = &mut self.buffers else {
            return;
        };
        // If compositor hasn't released the back buffer yet, roundtrip once so we never tear.
        if !back.released.load(Ordering::Acquire) {
            let _ = self.event_queue.roundtrip(&mut WlState);
        }
        if back.resize(w, h).is_err() {
            return;
        }
        draw(back.pixels_mut(), w as usize, h as usize);

        std::mem::swap(front, back);
        front.released.store(false, Ordering::Release);
        if let Some(ref surface) = self.wl_surface {
            surface.set_opaque_region(None);
            surface.attach(Some(&front.buffer), 0, 0);
            if surface.version() >= 4 {
                surface.damage_buffer(0, 0, w, h);
            } else {
                surface.damage(0, 0, i32::MAX, i32::MAX);
            }
            surface.commit();
        }
        if let Some(ref conn) = self.conn {
            let _ = conn.flush();
        }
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

    pub fn present_with<F>(&mut self, width: usize, height: usize, draw: F)
    where
        F: FnOnce(&mut [u32], usize, usize),
    {
        match self {
            Self::WaylandArgb(wl) => wl.present_with(draw),
            Self::Soft { surface, .. } => {
                if let Ok(mut buffer) = surface.buffer_mut() {
                    draw(&mut buffer, width, height);
                    let _ = buffer.present();
                }
            }
        }
    }
}
