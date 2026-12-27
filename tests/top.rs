//! `buildq top` in a real (pseudo) terminal, and `top --once`.
#![cfg(feature = "tui")]
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

mod system;
// The live view. Needs a terminal that a test can make, and that is one of unix.
#[cfg(unix)]
#[path = "system/terminal.rs"]
mod terminal;

fn lab(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("config"), "threads = 4\nmin_free_memory = off\n").unwrap();
    dir
}

fn buildq(dir: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_buildq"));
    for (k, _) in std::env::vars().filter(|(k, _)| k.starts_with("BUILDQ_")) {
        c.env_remove(k);
    }
    c.args(args)
        .current_dir(dir)
        .env("BUILDQ_CONFIG", dir.join("config"))
        .env("BUILDQ_DIR", dir.join("state"))
        .env("BUILDQ_LOG", dir.join("runs.log"))
        .env("BUILDQ_SENSOR_DIR", dir.join("sensors"))
        .env("BUILDQ_LOADAVG", dir.join("load"))
        .env("BUILDQ_PROCSTAT", dir.join("stat"))
        .env("TERM", "xterm-256color")
        .env("COLUMNS", "100")
        .stdin(Stdio::null());
    c
}

#[test]
fn once_shows_builds_and_changes_nothing() {
    let dir = lab("top-once");
    // For sh and for cmd.
    let command = if cfg!(windows) { "echo lane 1& echo nope" } else { "echo lane 1; echo nope" };
    let settings = "threads = 4\nmax_runs = 1\nmin_free_memory = off\ntop_filter = lane\n";
    fs::write(dir.join("config"), format!("{settings}top_command = \"{command}\"\n")).unwrap();
    let picture = || {
        let out = buildq(&dir, &["top", "--once"]).output().unwrap();
        assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let empty = picture();
    assert!(empty.contains("Running (0)") && empty.contains("│lane 1 ") && !empty.contains("│nope"), "{empty}");
    assert!(!dir.join("state").exists(), "looking makes no files");
    assert!(buildq(&dir, &["--key", "past", "sh", "-c", "exit 0"]).status().unwrap().success());

    let start = |key: &str| {
        // The sleeper has the name of a linker.
        system::sleeper(&dir.join("ld"));
        let text = "./ld \x1b[31m; exit 0";
        buildq(&dir, &["--key", key, "sh", "-c", text]).stderr(Stdio::null()).spawn().unwrap()
    };
    let mut builds = vec![start("one")];
    let until = |want: &[&str]| {
        let begin = Instant::now();
        loop {
            let p = picture();
            if want.iter().all(|w| p.contains(w)) {
                return p;
            }
            assert!(begin.elapsed() < Duration::from_secs(60), "{p}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let p = until(&["Running (1)", "one", "./ld"]);
    // Columns: build, age, threads, compiling, linking.
    let p = if p.contains(" 1/4     -         1 ") { p } else { until(&[" 1/4     -         1 "]) };
    assert!(p.contains("linking"));
    builds.push(start("two"));
    let p = until(&["Running (1)", "Waiting (1)", "1. two", "past", "ok"]);
    assert!(!p.contains('\x1b'));
    for mut b in builds {
        system::ask_to_end(b.id());
        system::end_of(&mut b);
    }
}

#[test]
fn without_a_terminal_it_says_what_to_do() {
    let out = buildq(&lab("top-pipe"), &["top"]).output().unwrap();
    assert_eq!(out.status.code(), Some(125));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--once"));
}
