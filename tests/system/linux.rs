use std::fs;
use std::path::{Path, PathBuf};

pub fn alive(pid: i32) -> bool {
    let s = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    s.rsplit(") ").next().is_some_and(|s| !s.is_empty() && !s.starts_with('Z'))
}

pub fn child_of(pid: u32) -> u32 {
    let s = fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")).unwrap();
    s.split_whitespace().next().expect("a child").parse().unwrap()
}

/// Processor time that a process used, in ticks of 10 ms.
pub fn ticks(pid: u32) -> u64 {
    let s = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let f: Vec<u64> = s.rsplit(") ").next().unwrap().split(' ').filter_map(|v| v.parse().ok()).collect();
    f[10] + f[11]
}

/// The files below `dir` that a process has open.
pub fn open_files(pid: i32, dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(format!("/proc/{pid}/fd"))
        .unwrap()
        .filter_map(|e| fs::read_link(e.unwrap().path()).ok())
        .filter(|p| p.starts_with(dir))
        .collect()
}

/// A shell command that starts a server in the background.
pub fn server() -> String {
    "setsid sleep 600".into()
}
