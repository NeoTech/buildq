//! `buildq top` in a real (pseudo) terminal, and `top --once`.
#![cfg(feature = "tui")]
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

mod system;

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
        .env("TERM", "xterm-256color")
        .env("COLUMNS", "100")
        .stdin(Stdio::null());
    c
}

struct Term {
    side: fs::File,
    screen: fs::File,
    child: Child,
    seen: String,
}

impl Drop for Term {
    fn drop(&mut self) {
        let _ = self.child.kill();
        while matches!(self.child.try_wait(), Ok(None)) {
            self.read();
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

type Settings = (libc::tcflag_t, libc::tcflag_t, libc::tcflag_t, libc::tcflag_t);

fn settings(f: &fs::File) -> Settings {
    unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        assert_eq!(libc::tcgetattr(f.as_raw_fd(), &mut t), 0);
        (t.c_iflag, t.c_oflag, t.c_cflag, t.c_lflag)
    }
}

impl Term {
    fn open(dir: &Path, panic: bool) -> (Term, Settings) {
        let (mut a, mut b) = (0, 0);
        let null = std::ptr::null_mut();
        let size = libc::winsize { ws_row: 15, ws_col: 80, ws_xpixel: 0, ws_ypixel: 0 };
        assert_eq!(unsafe { libc::openpty(&mut a, &mut b, null, null.cast(), &raw const size as *mut _) }, 0);
        let (screen, side) = unsafe { (fs::File::from_raw_fd(a), fs::File::from_raw_fd(b)) };
        // The program must not hold the other side of its own terminal.
        for f in [&screen, &side] {
            unsafe { libc::fcntl(f.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        }
        // Through our side: macOS closes the other one with the session.
        let before = settings(&screen);
        let mut c = buildq(dir, &["top"]);
        if panic {
            c.env("BUILDQ_TEST_PANIC", "1");
        }
        c.stdin(side.try_clone().unwrap()).stdout(side.try_clone().unwrap()).stderr(side.try_clone().unwrap());
        unsafe {
            c.pre_exec(|| {
                libc::setsid();
                libc::ioctl(0, libc::TIOCSCTTY as _, 0);
                Ok(())
            });
        }
        let child = c.spawn().unwrap();
        unsafe { libc::fcntl(screen.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
        (Term { side, screen, child, seen: String::new() }, before)
    }

    fn read(&mut self) {
        let mut b = [0; 8192];
        while let Ok(n) = self.screen.read(&mut b) {
            if n == 0 {
                break;
            }
            self.seen += &String::from_utf8_lossy(&b[..n]);
        }
    }

    /// Reads the screen meanwhile: macOS lets the program end only then.
    fn end(&mut self) -> ExitStatus {
        let begin = Instant::now();
        loop {
            self.read();
            if let Some(s) = self.child.try_wait().unwrap() {
                return s;
            }
            assert!(begin.elapsed() < Duration::from_secs(60), "it still runs: {:?}", self.seen);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Read for so many milliseconds.
    fn rest(&mut self, ms: u64) {
        let begin = Instant::now();
        while begin.elapsed() < Duration::from_millis(ms) {
            self.read();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn until(&mut self, text: &str) {
        let begin = Instant::now();
        while !self.seen.contains(text) {
            assert!(begin.elapsed() < Duration::from_secs(60), "no {text:?} in {:?}", self.seen);
            std::thread::sleep(Duration::from_millis(10));
            self.read();
        }
    }
}

const ENTER: &str = "\x1b[?1049h";
const LEAVE: &str = "\x1b[?1049l";
const CURSOR: &str = "\x1b[?25h";

#[test]
fn every_way_out_restores_the_terminal() {
    let dir = lab("top-quit");
    for way in ["q", "\x03", "TERM", "HUP"] {
        let (mut t, before) = Term::open(&dir, false);
        t.until(ENTER);
        t.until("Running");
        assert_ne!(settings(&t.screen), before);
        match way {
            "TERM" => drop(unsafe { libc::kill(t.child.id() as i32, libc::SIGTERM) }),
            "HUP" => drop(unsafe { libc::kill(t.child.id() as i32, libc::SIGHUP) }),
            key => t.screen.write_all(key.as_bytes()).unwrap(),
        }
        t.until(LEAVE);
        t.until(CURSOR);
        let s = t.end();
        let want = match way {
            "TERM" => Some(libc::SIGTERM),
            "HUP" => Some(libc::SIGHUP),
            _ => None,
        };
        assert_eq!((s.signal(), s.success()), (want, want.is_none()));
        assert_eq!(settings(&t.screen), before, "{way:?}");
    }
}

/// A closed window or a tmux server that ended: no program may stay behind.
#[test]
fn it_ends_when_the_terminal_goes_away() {
    let dir = lab("top-gone");
    for wait in [0, 30, 120, 260] {
        let (mut t, _) = Term::open(&dir, false);
        t.until("Running");
        std::thread::sleep(Duration::from_millis(wait));
        let null = || fs::File::open("/dev/null").unwrap();
        (t.side, t.screen) = (null(), null());
        let begin = Instant::now();
        while t.child.try_wait().unwrap().is_none() {
            assert!(begin.elapsed() < Duration::from_secs(20), "it still runs");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[cfg(debug_assertions)]
#[test]
fn a_panic_restores_the_terminal_and_can_be_read() {
    let (mut t, before) = Term::open(&lab("top-panic"), true);
    t.until("a test asked for this");
    let (leave, message) = (t.seen.find(LEAVE), t.seen.find("a test asked for this"));
    assert!(leave.is_some() && leave < message, "{:?}", t.seen);
    assert_eq!(t.end().code(), Some(101));
    t.until(CURSOR);
    assert_eq!(settings(&t.screen), before);
}

#[test]
fn it_draws_again_after_a_new_size_and_a_hanging_command_does_not_stop_it() {
    let dir = lab("top-size");
    fs::write(dir.join("config"), "threads = 4\ntop_command = \"echo x; sleep 1000\"\n").unwrap();
    let (mut t, _) = Term::open(&dir, false);
    t.until("Running");
    t.seen.clear();
    let size = libc::winsize { ws_row: 40, ws_col: 150, ws_xpixel: 0, ws_ypixel: 0 };
    assert_eq!(unsafe { libc::ioctl(t.screen.as_raw_fd(), libc::TIOCSWINSZ, &size) }, 0);
    // The last line of the new size.
    t.until("\x1b[40;");
    t.screen.write_all(b"q").unwrap();
    t.until(LEAVE);
    assert!(t.end().success());
}

#[test]
fn only_the_settings_and_the_pause_write_the_file() {
    let dir = lab("top-settings");
    let text = "# mine\nthreads = 2\nmin_free_memory = off\n";
    fs::write(dir.join("config"), text).unwrap();
    let now = || fs::read_to_string(dir.join("config")).unwrap();
    // The terminal of macOS holds little, so the screen must be read all the time.
    let until = |t: &mut Term, want: &str| {
        let begin = Instant::now();
        while now() != want {
            assert!(begin.elapsed() < Duration::from_secs(60), "{}\n{:?}", now(), t.seen);
            t.rest(10);
        }
    };
    let (mut t, _) = Term::open(&dir, false);
    t.until("Running");
    let others: String = (' '..='~').filter(|c| !"qQspy".contains(*c)).collect();
    t.screen.write_all(others.as_bytes()).unwrap();
    t.screen.write_all(b"\r\x1b[A\x1b[B").unwrap();
    // Open, change, cancel.
    t.screen.write_all(b"s1").unwrap();
    t.until("takes effect for");
    t.screen.write_all(b"\x1b").unwrap();
    t.rest(300);
    // A pause that is not confirmed.
    t.screen.write_all(b"p").unwrap();
    t.until("y = yes");
    t.screen.write_all(b"n").unwrap();
    t.rest(300);
    assert_eq!(now(), text);
    // threads: one down with the arrow.
    t.screen.write_all(b"s\x1b[D\r").unwrap();
    until(&mut t, "# mine\nthreads = 1\nmin_free_memory = off\n");
    t.until("saved");
    assert_eq!(fs::read_to_string(dir.join("config.bak")).unwrap(), text);
    t.screen.write_all(b"py").unwrap();
    until(&mut t, "# mine\nthreads = 1\nmin_free_memory = off\npaused = on\n");
    t.until("PAUSED");
    t.screen.write_all(b"p").unwrap();
    until(&mut t, "# mine\nthreads = 1\nmin_free_memory = off\npaused = off\n");
    t.screen.write_all(b"q").unwrap();
    t.until(LEAVE);
}

#[test]
fn once_shows_builds_and_changes_nothing() {
    let dir = lab("top-once");
    fs::write(
        dir.join("config"),
        "threads = 4\nmax_runs = 1\nmin_free_memory = off\ntop_command = \"echo lane 1; echo nope\"\ntop_filter = lane\n",
    )
    .unwrap();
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
        if cfg!(target_os = "macos") {
            // There, a script has the name of its shell.
            if !dir.join("ld").exists() {
                fs::copy(system::stand_in(), dir.join("ld")).unwrap();
            }
        } else {
            fs::write(dir.join("ld"), "#!/bin/sh\nsleep 600\nexit 0\n").unwrap();
            fs::set_permissions(dir.join("ld"), fs::Permissions::from_mode(0o755)).unwrap();
        }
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
        unsafe { libc::kill(b.id() as i32, libc::SIGTERM) };
        system::end_of(&mut b);
    }
}

#[test]
fn without_a_terminal_it_says_what_to_do() {
    let out = buildq(&lab("top-pipe"), &["top"]).output().unwrap();
    assert_eq!(out.status.code(), Some(125));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--once"));
}
