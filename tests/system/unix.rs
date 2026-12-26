use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, ExitStatus};

pub fn signal(pid: u32, sig: i32) {
    assert_eq!(unsafe { libc::kill(pid as i32, sig) }, 0);
}

/// End a process so that it can do nothing about it.
pub fn kill_hard(pid: u32) {
    signal(pid, libc::SIGKILL);
}

pub fn was_killed_hard(s: ExitStatus) -> bool {
    s.signal() == Some(libc::SIGKILL)
}

pub fn ask_to_end(pid: u32) {
    signal(pid, libc::SIGTERM);
}

/// The processes of a build, from the outside in.
pub fn chain(front: u32) -> Vec<(&'static str, u32)> {
    let keeper = super::child_of(front);
    vec![("front", front), ("keeper", keeper), ("command", super::child_of(keeper))]
}

/// The process that waits and holds the locks.
pub fn keeper(front: u32) -> u32 {
    super::child_of(front)
}

/// A program that sleeps and has this name in the list of processes.
pub fn sleeper(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    // On macOS a script has the name of its shell.
    if cfg!(target_os = "macos") {
        if !path.exists() {
            std::fs::copy(super::stand_in(), path).unwrap();
        }
    } else {
        std::fs::write(path, "#!/bin/sh\nsleep 600\nexit 0\n").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

pub fn list() -> String {
    let all = Command::new("ps").args(["-axo", "pid,ppid,pgid,stat,command"]).output().unwrap();
    String::from_utf8_lossy(&all.stdout).into_owned()
}
