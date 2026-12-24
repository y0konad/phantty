//! Pure Linux PTY (pseudoterminal) management using `libc`.
//! Zero extra crate bloat, clean child reaping, non-blocking I/O, and immediate EOF detection.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Build the `winsize` the kernel and the child must see (S9).
///
/// `ws_col` / `ws_row` are the grid in cells and `ws_xpixel` / `ws_ypixel` are the
/// grid in pixels, derived from the very same integer cell metrics the grid uses:
/// window padding and the sub-cell remainder never reach the PTY geometry. Every
/// field saturates into the `u16` range the kernel struct carries.
pub fn winsize_for(
    cols: usize,
    rows: usize,
    cell_width: usize,
    cell_height: usize,
) -> libc::winsize {
    let cols = cols.clamp(1, u16::MAX as usize) as u16;
    let rows = rows.clamp(1, u16::MAX as usize) as u16;
    let to_u16 = |px: usize| px.min(u16::MAX as usize) as u16;
    libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: to_u16((cols as usize).saturating_mul(cell_width)),
        ws_ypixel: to_u16((rows as usize).saturating_mul(cell_height)),
    }
}

/// Whether `next` is an effective size change over `previous` (S9, second clause).
///
/// The kernel compares the whole `winsize` struct and raises `SIGWINCH` on any field
/// change, so a repeat write is at best useless and at worst a signal storm for the
/// child: only a real difference warrants the `TIOCSWINSZ` ioctl.
fn winsize_differs(previous: Option<libc::winsize>, next: libc::winsize) -> bool {
    match previous {
        None => true,
        Some(prev) => {
            prev.ws_col != next.ws_col
                || prev.ws_row != next.ws_row
                || prev.ws_xpixel != next.ws_xpixel
                || prev.ws_ypixel != next.ws_ypixel
        }
    }
}

/// Write every byte of `data` through `write`, which reports how many bytes it
/// accepted (S7).
///
/// A short write advances the slice and loops; a `0`-byte write on a non-empty
/// slice can never make progress, so it is reported as `WriteZero` instead of
/// spinning forever. `EINTR` is retried, any other error is returned as is.
fn write_all_with<F>(mut data: &[u8], mut write: F) -> io::Result<()>
where
    F: FnMut(&[u8]) -> io::Result<usize>,
{
    while !data.is_empty() {
        match write(data) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "write returned 0 bytes on a non-empty buffer",
                ))
            }
            Ok(n) => data = &data[n..],
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

pub struct Pty {
    master_fd: RawFd,
    /// `eventfd` signaled on drop so the reader thread wakes out of `poll(-1)`
    /// immediately even if the child (or a grandchild) ignores SIGHUP.
    wake_fd: RawFd,
    child_pid: libc::pid_t,
    alive: Arc<AtomicBool>,
    /// Last `winsize` the kernel was told about, so an unchanged size skips the ioctl.
    last_winsize: libc::winsize,
}

impl Pty {
    /// Spawn a shell or custom command attached to a new pseudoterminal.
    /// `cell_width` / `cell_height` are the grid metrics the pixel geometry derives from.
    pub fn spawn(
        shell: &str,
        command: Option<&[String]>,
        cols: usize,
        rows: usize,
        cell_width: usize,
        cell_height: usize,
    ) -> io::Result<Self> {
        let mut master: RawFd = -1;
        let mut slave: RawFd = -1;
        let ws = winsize_for(cols, rows, cell_width, cell_height);

        // Open PTY pair
        let ret = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &ws as *const libc::winsize as *mut libc::winsize,
            )
        };
        if ret != 0 {
            return Err(io::Error::last_os_error());
        }

        // Set CLOEXEC on master so child doesn't inherit it
        unsafe {
            let flags = libc::fcntl(master, libc::F_GETFD);
            if flags >= 0 {
                libc::fcntl(master, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }

        // Prepare exec arguments BEFORE fork (async-signal-safe)
        let (prog_c, argv_c): (CString, Vec<CString>) = if let Some(cmd) = command {
            if cmd.is_empty() {
                let sh = CString::new(shell).unwrap_or_else(|_| CString::new("/bin/sh").unwrap());
                (sh.clone(), vec![sh])
            } else {
                let prog = CString::new(cmd[0].as_str())
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
                let mut args = Vec::with_capacity(cmd.len());
                for a in cmd {
                    args.push(
                        CString::new(a.as_str())
                            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?,
                    );
                }
                (prog, args)
            }
        } else {
            let sh = CString::new(shell).unwrap_or_else(|_| CString::new("/bin/sh").unwrap());
            // Login-style argv[0] or standard shell invocation
            (sh.clone(), vec![sh])
        };

        let mut argv_ptrs: Vec<*const libc::c_char> = argv_c.iter().map(|s| s.as_ptr()).collect();
        argv_ptrs.push(std::ptr::null());

        // Prepare environment BEFORE fork() so the child process is 100% async-signal-safe
        // (no heap allocations or libc::setenv after fork in a multithreaded process).
        let overrides = [
            ("TERM", "xterm-256color"),
            ("COLORTERM", "truecolor"),
            ("TERM_PROGRAM", "phantty"),
            ("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION")),
        ];
        let mut env_c: Vec<CString> = Vec::new();
        for (k, v) in std::env::vars() {
            if overrides.iter().any(|(ok, _)| *ok == k) {
                continue;
            }
            if let Ok(entry) = CString::new(format!("{}={}", k, v)) {
                env_c.push(entry);
            }
        }
        for (k, v) in overrides {
            if let Ok(entry) = CString::new(format!("{}={}", k, v)) {
                env_c.push(entry);
            }
        }
        let mut envp_ptrs: Vec<*const libc::c_char> = env_c.iter().map(|s| s.as_ptr()).collect();
        envp_ptrs.push(std::ptr::null());

        let pid = unsafe { libc::fork() };
        if pid < 0 {
            let err = io::Error::last_os_error();
            unsafe {
                libc::close(master);
                libc::close(slave);
            }
            return Err(err);
        }

        if pid == 0 {
            // === Child process ===
            unsafe {
                libc::close(master);

                // Reset default signal handlers
                libc::signal(libc::SIGCHLD, libc::SIG_DFL);
                libc::signal(libc::SIGHUP, libc::SIG_DFL);
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                libc::signal(libc::SIGQUIT, libc::SIG_DFL);
                libc::signal(libc::SIGTERM, libc::SIG_DFL);
                libc::signal(libc::SIGALRM, libc::SIG_DFL);

                // Create new session and acquire controlling terminal
                libc::setsid();
                libc::ioctl(slave, libc::TIOCSCTTY as _, 0);

                libc::dup2(slave, 0);
                libc::dup2(slave, 1);
                libc::dup2(slave, 2);
                if slave > 2 {
                    libc::close(slave);
                }

                libc::execvpe(prog_c.as_ptr(), argv_ptrs.as_ptr(), envp_ptrs.as_ptr());
                libc::_exit(127);
            }
        }

        // === Parent process ===
        unsafe {
            libc::close(slave);
        }

        let wake_fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if wake_fd < 0 {
            let err = io::Error::last_os_error();
            unsafe {
                libc::kill(-pid, libc::SIGHUP);
                libc::kill(pid, libc::SIGHUP);
                libc::close(master);
            }
            return Err(err);
        }

        Ok(Self {
            master_fd: master,
            wake_fd,
            child_pid: pid,
            alive: Arc::new(AtomicBool::new(true)),
            last_winsize: ws,
        })
    }

    /// Raw file descriptor of the PTY master (for the dedicated reader thread).
    #[inline]
    pub fn master_fd(&self) -> RawFd {
        self.master_fd
    }

    /// Raw file descriptor of the wakeup `eventfd` signaled when this PTY closes.
    #[inline]
    pub fn wake_fd(&self) -> RawFd {
        self.wake_fd
    }

    /// Pid of the process the pty was spawned with.
    #[inline]
    pub fn child_pid(&self) -> libc::pid_t {
        self.child_pid
    }

    #[inline]
    pub fn alive_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.alive)
    }

    /// Write bytes to the PTY (handles partial writes and EINTR).
    pub fn write_all(&self, data: &[u8]) -> io::Result<()> {
        write_all_fd(self.master_fd, data)
    }

    /// Write a large payload (e.g. clipboard paste > 4 KiB) without blocking the UI
    /// event loop. Duplicates `master_fd` into an `OwnedFd` and streams on a short-lived
    /// thread so a slow child can never freeze or deadlock the terminal UI.
    pub fn write_all_async(&self, data: Vec<u8>) -> io::Result<()> {
        if data.len() <= 4096 {
            return self.write_all(&data);
        }
        let dup = unsafe { libc::fcntl(self.master_fd, libc::F_DUPFD_CLOEXEC, 0) };
        if dup < 0 {
            return self.write_all(&data);
        }
        let owned = unsafe { OwnedFd::from_raw_fd(dup) };
        std::thread::Builder::new()
            .name("pty-paste".into())
            .spawn(move || {
                let _ = write_all_fd(owned.as_raw_fd(), &data);
            })
            .map(|_| ())
            .or_else(|_| self.write_all(&[]))
    }

    /// Notify the kernel & child process of a terminal resize. The `winsize` carries
    /// the grid in cells plus the grid in pixels (S9); an unchanged size is a no-op.
    pub fn resize(
        &mut self,
        cols: usize,
        rows: usize,
        cell_width: usize,
        cell_height: usize,
    ) -> io::Result<()> {
        let ws = winsize_for(cols, rows, cell_width, cell_height);
        if !winsize_differs(Some(self.last_winsize), ws) {
            return Ok(());
        }
        let ret = unsafe { libc::ioctl(self.master_fd, libc::TIOCSWINSZ, &ws) };
        if ret != 0 {
            Err(io::Error::last_os_error())
        } else {
            self.last_winsize = ws;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{winsize_differs, winsize_for, write_all_with};
    use std::io;

    #[test]
    fn winsize_carries_the_grid_in_cells_and_in_grid_pixels() {
        // 80 x 24 cells with an 8 x 17 metric: the kernel must see the grid, not
        // the framebuffer (padding and the sub-cell remainder stay in phantty).
        let ws = winsize_for(80, 24, 8, 17);
        assert_eq!(ws.ws_col, 80);
        assert_eq!(ws.ws_row, 24);
        assert_eq!(ws.ws_xpixel, 640);
        assert_eq!(ws.ws_ypixel, 408);
    }

    #[test]
    fn winsize_clamps_into_the_u16_range_without_panicking() {
        let ws = winsize_for(70_000, 5_000, 8, 17);
        assert_eq!(ws.ws_col, u16::MAX);
        assert_eq!(ws.ws_row, 5_000);
        assert_eq!(ws.ws_xpixel, u16::MAX);
        assert_eq!(ws.ws_ypixel, u16::MAX);
    }

    #[test]
    fn identical_winsize_is_not_sent_again() {
        let ws = winsize_for(80, 24, 8, 17);
        assert!(winsize_differs(None, ws), "the first size is always sent");
        assert!(
            !winsize_differs(Some(ws), winsize_for(80, 24, 8, 17)),
            "the same tuple twice must skip the ioctl"
        );
    }

    #[test]
    fn changed_pixel_size_is_sent() {
        let ws = winsize_for(80, 24, 8, 17);
        assert!(winsize_differs(Some(ws), winsize_for(80, 24, 9, 17)));
        assert!(winsize_differs(Some(ws), winsize_for(80, 24, 8, 18)));
    }

    #[test]
    fn changed_cell_size_is_sent() {
        let ws = winsize_for(80, 24, 8, 17);
        assert!(winsize_differs(Some(ws), winsize_for(81, 24, 8, 17)));
        assert!(winsize_differs(Some(ws), winsize_for(80, 25, 8, 17)));
    }

    // --- S7 (hardening): write_all cannot spin on a 0-byte write ---

    #[test]
    fn zero_byte_write_is_an_error_instead_of_a_spin() {
        let mut calls = 0usize;
        let result = write_all_with(b"payload", |_buf| {
            calls += 1;
            Ok(0)
        });
        let err = result.expect_err("a 0-byte write must not loop forever");
        assert_eq!(err.kind(), io::ErrorKind::WriteZero);
        assert_eq!(calls, 1, "the loop must stop at the first 0-byte write");
    }

    #[test]
    fn short_writes_advance_until_every_byte_is_written() {
        let mut written = Vec::new();
        let result = write_all_with(b"abcdefgh", |buf| {
            let n = buf.len().min(3);
            written.extend_from_slice(&buf[..n]);
            Ok(n)
        });
        assert!(result.is_ok());
        assert_eq!(written, b"abcdefgh");
    }

    #[test]
    fn interrupted_write_is_retried_and_other_errors_propagate() {
        let mut calls = 0usize;
        let result = write_all_with(b"xy", |buf| {
            calls += 1;
            if calls == 1 {
                Err(io::Error::from(io::ErrorKind::Interrupted))
            } else {
                Ok(buf.len())
            }
        });
        assert!(result.is_ok());
        assert_eq!(calls, 2, "EINTR is retried, not returned");

        let result = write_all_with(b"xy", |_buf| Err(io::Error::from(io::ErrorKind::BrokenPipe)));
        assert_eq!(
            result.expect_err("a real error stops the loop").kind(),
            io::ErrorKind::BrokenPipe
        );
    }
}

/// Write every byte of `data` to `fd`, retrying `EINTR` and rejecting 0-byte stalls.
pub fn write_all_fd(fd: RawFd, data: &[u8]) -> io::Result<()> {
    write_all_with(data, |buf| {
        let n = unsafe { libc::write(fd, buf.as_ptr() as *const libc::c_void, buf.len()) };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(n as usize)
        }
    })
}

impl Drop for Pty {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        unsafe {
            let one: u64 = 1;
            let _ = libc::write(
                self.wake_fd,
                &one as *const u64 as *const libc::c_void,
                std::mem::size_of::<u64>(),
            );
            // Signal both the foreground session process group and the direct child.
            libc::kill(-self.child_pid, libc::SIGHUP);
            libc::kill(self.child_pid, libc::SIGHUP);
            libc::close(self.master_fd);
            libc::close(self.wake_fd);
            // Non-blocking reap attempt; any slower child is swept by App::reap_zombies.
            let mut status: libc::c_int = 0;
            libc::waitpid(self.child_pid, &mut status, libc::WNOHANG);
        }
    }
}
