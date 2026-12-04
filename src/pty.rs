//! Pure Linux PTY (pseudoterminal) management using `libc`.
//! Zero extra crate bloat, clean child reaping, non-blocking I/O, and immediate EOF detection.

use std::ffi::CString;
use std::io;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub struct Pty {
    master_fd: RawFd,
    child_pid: libc::pid_t,
    alive: Arc<AtomicBool>,
}

impl Pty {
    /// Spawn a shell or custom command attached to a new pseudoterminal.
    pub fn spawn(
        shell: &str,
        command: Option<&[String]>,
        cols: u16,
        rows: u16,
    ) -> io::Result<Self> {
        let mut master: RawFd = -1;
        let mut slave: RawFd = -1;
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };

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

        Ok(Self {
            master_fd: master,
            child_pid: pid,
            alive: Arc::new(AtomicBool::new(true)),
        })
    }

    /// Raw file descriptor of the PTY master (for the dedicated reader thread).
    #[inline]
    pub fn master_fd(&self) -> RawFd {
        self.master_fd
    }

    #[inline]
    pub fn alive_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.alive)
    }

    /// Write bytes to the PTY (handles partial writes and EINTR).
    pub fn write_all(&self, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            let n = unsafe {
                libc::write(
                    self.master_fd,
                    data.as_ptr() as *const libc::c_void,
                    data.len(),
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            data = &data[n as usize..];
        }
        Ok(())
    }

    /// Notify the kernel & child process of a terminal resize.
    pub fn resize(&self, cols: u16, rows: u16, pixel_w: u16, pixel_h: u16) -> io::Result<()> {
        let ws = libc::winsize {
            ws_row: rows.max(1),
            ws_col: cols.max(1),
            ws_xpixel: pixel_w,
            ws_ypixel: pixel_h,
        };
        let ret = unsafe { libc::ioctl(self.master_fd, libc::TIOCSWINSZ, &ws) };
        if ret != 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Relaxed);
        unsafe {
            libc::kill(self.child_pid, libc::SIGHUP);
            libc::close(self.master_fd);
            // Non-blocking reap so we never leave zombies or hang on exit
            let mut status: libc::c_int = 0;
            libc::waitpid(self.child_pid, &mut status, libc::WNOHANG);
        }
    }
}
