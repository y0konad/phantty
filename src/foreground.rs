//! What runs in the foreground of a pty: the coding agent (if any) and the folder.
//!
//! Read from `/proc`, so the tab label does not depend on what the program
//! publishes as its title.

use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::windows::Agent;

fn cached_home() -> Option<&'static Path> {
    static HOME: OnceLock<Option<PathBuf>> = OnceLock::new();
    HOME.get_or_init(|| std::env::var_os("HOME").map(PathBuf::from))
        .as_deref()
}

/// Programs that only run a script, so the script is what names them.
const INTERPRETERS: [&str; 6] = ["node", "bun", "sh", "bash", "python", "python3"];

fn agent_named(name: &str) -> Option<Agent> {
    match name.rsplit('/').next() {
        Some("claude") => Some(Agent::Claude),
        Some("pi") => Some(Agent::Pi),
        Some("agy") => Some(Agent::Agy),
        _ => None,
    }
}

/// The agent a process is, from its `comm` and command line.
///
/// Only the program itself counts (`comm`, `argv[0]`, or the script an
/// interpreter runs), so `vim claude` stays a plain editor.
pub fn agent_of(comm: &str, argv: &[&str]) -> Option<Agent> {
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
pub fn folder_label(cwd: &Path, home: Option<&Path>) -> String {
    if home == Some(cwd) {
        return "~".to_string();
    }
    match cwd.file_name() {
        Some(name) => name.to_string_lossy().into_owned(),
        None => cwd.to_string_lossy().into_owned(),
    }
}

fn cwd_of(pid: libc::pid_t) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

/// Probe the foreground process of the pty behind `master_fd`, falling back to
/// `child` (the shell) when the foreground one cannot be read (another user's
/// process, or a group whose leader already exited).
pub fn probe(master_fd: RawFd, child: libc::pid_t) -> Option<(Option<Agent>, String)> {
    // SAFETY: tcgetpgrp only reads the descriptor; a bad one returns -1.
    let group = unsafe { libc::tcgetpgrp(master_fd) };
    let pid = if group > 0 { group } else { child };

    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
    let comm_trimmed = comm.trim();
    let agent = agent_named(comm_trimmed).or_else(|| {
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let cmdline = String::from_utf8_lossy(&cmdline);
        let argv: Vec<&str> = cmdline.split('\0').filter(|a| !a.is_empty()).collect();
        agent_of(comm_trimmed, &argv)
    });

    let cwd = cwd_of(pid).or_else(|| cwd_of(child))?;
    Some((agent, folder_label(&cwd, cached_home())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pty::Pty;
    use std::time::{Duration, Instant};

    #[test]
    fn agents_are_recognized_by_name_or_by_the_script_an_interpreter_runs() {
        assert_eq!(agent_of("claude", &["claude"]), Some(Agent::Claude));
        assert_eq!(agent_of("agy", &["agy", "--x"]), Some(Agent::Agy));
        assert_eq!(agent_of("pi", &["pi"]), Some(Agent::Pi));
        assert_eq!(
            agent_of("node", &["node", "--v8-pool-size=1", "/home/u/.local/bin/pi"]),
            Some(Agent::Pi)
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
    fn probe_reads_the_agent_and_folder_of_a_real_pty() {
        let command: Vec<String> = ["bash", "-c", "cd /usr/share && exec -a claude sleep 5"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let pty = Pty::spawn("/bin/sh", Some(&command), 80, 24, 8, 16).unwrap();
        let expected = Some((Some(Agent::Claude), "share".to_string()));
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut seen = probe(pty.master_fd(), pty.child_pid());
        while seen != expected && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            seen = probe(pty.master_fd(), pty.child_pid());
        }
        assert_eq!(seen, expected);
    }
}
