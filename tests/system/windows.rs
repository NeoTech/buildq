use std::path::Path;
use std::process::{Command, ExitStatus};

use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::*;

/// Do something with a process, if it is there.
fn with<T>(pid: u32, rights: u32, f: impl FnOnce(*mut std::ffi::c_void) -> T) -> Option<T> {
    unsafe {
        let p = OpenProcess(rights, 0, pid);
        (!p.is_null()).then(|| {
            let t = f(p);
            CloseHandle(p);
            t
        })
    }
}

pub fn alive(pid: i32) -> bool {
    with(pid as u32, PROCESS_SYNCHRONIZE, |p| unsafe { WaitForSingleObject(p, 0) } == WAIT_TIMEOUT).unwrap_or(false)
}

fn ask(line: &str) -> String {
    let out = Command::new("powershell").args(["-NoProfile", "-Command", line]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

pub fn child_of(pid: u32) -> u32 {
    let text = ask(&format!(
        "Get-CimInstance Win32_Process -Filter 'ParentProcessId={pid}' | ? Name -ne conhost.exe | % ProcessId"
    ));
    text.split_whitespace().next().expect("a child").parse().unwrap()
}

/// Processor time that a process used, in ticks of 10 ms.
pub fn ticks(pid: u32) -> u64 {
    let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut a, mut b, mut kernel, mut user) = (zero, zero, zero, zero);
    let read = |p| unsafe { GetProcessTimes(p, &mut a, &mut b, &mut kernel, &mut user) };
    assert_eq!(with(pid, PROCESS_QUERY_LIMITED_INFORMATION, read), Some(1));
    // In units of 100 ns.
    [kernel, user].iter().map(|t| (u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime)) / 100_000).sum()
}

/// End a process so that it can do nothing about it.
pub fn kill_hard(pid: u32) {
    assert_eq!(with(pid, PROCESS_TERMINATE, |p| unsafe { TerminateProcess(p, 9) }), Some(1));
}

/// Windows has no signals; this is the number that `kill_hard` gives.
pub fn was_killed_hard(s: ExitStatus) -> bool {
    s.code() == Some(9)
}

/// Only a console could ask, and the tests share theirs.
pub fn ask_to_end(pid: u32) {
    kill_hard(pid);
}

/// The processes of a build, from the outside in. buildq is one process here.
pub fn chain(front: u32) -> Vec<(&'static str, u32)> {
    vec![("front", front), ("command", child_of(front))]
}

/// The process that waits and holds the locks.
pub fn keeper(front: u32) -> u32 {
    front
}

/// A program that sleeps and has this name in the list of processes.
pub fn sleeper(path: &Path) {
    let path = path.with_extension("exe");
    if !path.exists() {
        std::fs::copy(super::stand_in(), path).unwrap();
    }
}

pub fn list() -> String {
    ask("Get-CimInstance Win32_Process | % { \"$($_.ProcessId) $($_.ParentProcessId) $($_.CommandLine)\" }")
}
