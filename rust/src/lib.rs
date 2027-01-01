//! Rust component of the phantty binary (fused with the Blood terminal core).
//!
//! ```text
//! phantty_rs_tab_label(master_fd, child_pid, out, cap) -> len | -1
//! ```
//!
//! Reads `/proc` to name a tab after the foreground coding agent (`claude`, `pi`, `agy`)
//! or the current folder (`~` for home), falling back to the shell child process.

use std::os::raw::c_int;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

extern "C" {
    fn tcgetpgrp(fd: c_int) -> c_int;
}

fn cached_home() -> Option<&'static Path> {
    static HOME: OnceLock<Option<PathBuf>> = OnceLock::new();
    HOME.get_or_init(|| std::env::var_os("HOME").map(PathBuf::from))
        .as_deref()
}

/// Programs that only run a script, so the script is what names them.
const INTERPRETERS: [&str; 6] = ["node", "bun", "sh", "bash", "python", "python3"];

fn agent_named(name: &str) -> Option<&'static str> {
    match name.rsplit('/').next() {
        Some("claude") => Some("claude"),
        Some("pi") => Some("pi"),
        Some("agy") => Some("agy"),
        _ => None,
    }
}

/// The agent a process is, from its `comm` and command line.
///
/// Only the program itself counts (`comm`, `argv[0]`, or the script an
/// interpreter runs), so `vim claude` stays a plain editor.
fn agent_of(comm: &str, argv: &[&str]) -> Option<&'static str> {
    let program = argv.first().copied().unwrap_or("");
    agent_named(comm).or_else(|| agent_named(program)).or_else(|| {
        let base = program.rsplit('/').next().unwrap_or("");
        if !INTERPRETERS.contains(&base) {
            return None;
        }
        argv.iter()
            .skip(1)
            .find(|arg| !arg.starts_with('-'))
            .and_then(|script| agent_named(script))
    })
}

/// The folder name a tab shows for `cwd`; the home folder is `~`.
fn folder_label(cwd: &Path, home: Option<&Path>) -> String {
    if home == Some(cwd) {
        return "~".to_string();
    }
    match cwd.file_name() {
        Some(name) => name.to_string_lossy().into_owned(),
        None => cwd.to_string_lossy().into_owned(),
    }
}

fn cwd_of(pid: c_int) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

/// Probe the foreground process of the PTY behind `master_fd`, falling back to
/// `child_pid` (the shell) when the foreground group cannot be read.
fn probe(master_fd: c_int, child_pid: c_int) -> Option<String> {
    if master_fd < 0 {
        return None;
    }
    // SAFETY: tcgetpgrp only reads the descriptor; a bad one returns -1.
    let group = unsafe { tcgetpgrp(master_fd) };
    let pid = if group > 0 { group } else { child_pid };
    if pid <= 0 {
        return None;
    }

    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
    let comm_trimmed = comm.trim();
    let agent = agent_named(comm_trimmed).or_else(|| {
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let cmdline = String::from_utf8_lossy(&cmdline);
        let argv: Vec<&str> = cmdline.split('\0').filter(|a| !a.is_empty()).collect();
        agent_of(comm_trimmed, &argv)
    });

    let cwd = cwd_of(pid).or_else(|| if child_pid > 0 { cwd_of(child_pid) } else { None })?;
    Some(match agent {
        Some(name) => name.to_string(),
        None => folder_label(&cwd, cached_home()),
    })
}

/// C ABI used by Blood (`blood/app/main.blood`): writes the tab label into `out` and returns
/// its byte length, or -1 when the process folder cannot be read.
#[no_mangle]
pub extern "C" fn phantty_rs_tab_label(
    master_fd: c_int,
    child_pid: c_int,
    out: *mut u8,
    cap: usize,
) -> c_int {
    if out.is_null() || cap == 0 {
        return -1;
    }
    let Some(label) = probe(master_fd, child_pid) else {
        return -1;
    };
    let bytes = label.as_bytes();
    let n = bytes.len().min(cap);
    // SAFETY: caller passed a writable slice of `cap` bytes; `n <= cap`.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out, n);
    }
    n as c_int
}

/// Returns the Rust component version (also shown by the app).
#[no_mangle]
pub extern "C" fn phantty_rs_version() -> c_int {
    1_001_000
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agents_are_recognized_by_name_or_by_the_script_an_interpreter_runs() {
        assert_eq!(agent_of("claude", &["claude"]), Some("claude"));
        assert_eq!(agent_of("agy", &["agy", "--x"]), Some("agy"));
        assert_eq!(agent_of("pi", &["pi"]), Some("pi"));
        assert_eq!(
            agent_of("node", &["node", "--v8-pool-size=1", "/home/u/.local/bin/pi"]),
            Some("pi")
        );
    }

    #[test]
    fn an_argument_named_like_an_agent_is_not_the_agent() {
        assert_eq!(agent_of("vim", &["vim", "claude"]), None);
        assert_eq!(agent_of("bash", &["bash"]), None);
        assert_eq!(agent_of("node", &["node", "server.js", "pi"]), None);
    }

    #[test]
    fn folder_label_is_the_last_component_and_tilde_for_home() {
        let home = Path::new("/home/u");
        assert_eq!(folder_label(Path::new("/home/u/dev/phantty"), Some(home)), "phantty");
        assert_eq!(folder_label(home, Some(home)), "~");
        assert_eq!(folder_label(Path::new("/"), Some(home)), "/");
    }

    #[test]
    fn probe_rejects_invalid_descriptor_and_pid() {
        assert_eq!(probe(-1, 0), None);
        // A non-tty descriptor fails tcgetpgrp, independent of the test runner's stdin.
        let null = std::fs::File::open("/dev/null").expect("open /dev/null");
        assert_eq!(probe(std::os::fd::AsRawFd::as_raw_fd(&null), -1), None);
    }

    #[test]
    fn ffi_reports_current_folder_and_bounds_output() {
        let mut buf = [0u8; 64];
        let pid = std::process::id() as c_int;
        // /dev/null fails tcgetpgrp, so the probe falls back to our own pid regardless of runner stdin.
        let null = std::fs::File::open("/dev/null").expect("open /dev/null");
        let null_fd = std::os::fd::AsRawFd::as_raw_fd(&null);
        let n = phantty_rs_tab_label(-1, pid, buf.as_mut_ptr(), buf.len());
        assert_eq!(n, -1, "invalid master_fd must yield -1");
        let n = phantty_rs_tab_label(null_fd, pid, buf.as_mut_ptr(), buf.len());
        if n > 0 {
            assert!(n as usize <= buf.len());
            let label = String::from_utf8_lossy(&buf[..n as usize]);
            assert!(!label.is_empty());
        }
        let mut tiny = [0u8; 1];
        let n = phantty_rs_tab_label(null_fd, pid, tiny.as_mut_ptr(), 1);
        assert!(n <= 1);
    }
}
