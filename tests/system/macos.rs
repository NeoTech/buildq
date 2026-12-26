use std::path::{Path, PathBuf};
use std::process::Command;

fn ask(program: &str, args: &[&str]) -> String {
    String::from_utf8(Command::new(program).args(args).output().unwrap().stdout).unwrap()
}

pub fn alive(pid: i32) -> bool {
    let state = ask("ps", &["-o", "stat=", "-p", &pid.to_string()]);
    !state.trim().is_empty() && !state.contains('Z')
}

pub fn child_of(pid: u32) -> u32 {
    ask("pgrep", &["-P", &pid.to_string()]).split_whitespace().next().expect("a child").parse().unwrap()
}

/// Processor time that a process used, in ticks of 10 ms.
pub fn ticks(pid: u32) -> u64 {
    // minutes:seconds.hundredths
    let time = ask("ps", &["-o", "cputime=", "-p", &pid.to_string()]);
    let (minutes, seconds) = time.trim().rsplit_once(':').unwrap();
    minutes.parse::<u64>().unwrap() * 6000 + (seconds.parse::<f64>().unwrap() * 100.0) as u64
}

/// The files below `dir` that a process has open.
pub fn open_files(pid: i32, dir: &Path) -> Vec<PathBuf> {
    let list = ask("/usr/sbin/lsof", &["-Fn", "-p", &pid.to_string()]);
    assert!(list.contains("\nn/"), "lsof shows no files: {list}");
    let dir = dir.canonicalize().unwrap();
    list.lines().filter_map(|l| l.strip_prefix('n')).map(PathBuf::from).filter(|p| p.starts_with(&dir)).collect()
}

/// A shell command that starts a server in the background.
pub fn server() -> String {
    format!("'{}' server", super::stand_in().display())
}
