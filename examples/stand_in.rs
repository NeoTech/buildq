//! For the tests only: a stand-in for a build, where the shell of the system
//! cannot do what tests/builds.rs needs (bash on macOS is version 3.2).
//!
//! - `steps NAME STEPS PEAK [WAIT]` does the same as `STEPS` in tests/builds.rs.
//! - `server` makes its own session, as a server does, and sleeps.
//! - `ints N CODE` reads `hello`, then writes a line for each SIGINT, and ends with
//!   CODE after N of them.
//! - Anything else sleeps.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

fn dir() -> PathBuf {
    std::env::var_os("DIR").expect("DIR").into()
}

fn log(line: &str) {
    let mut f = OpenOptions::new().append(true).open(dir().join("log")).unwrap();
    f.write_all(line.as_bytes()).unwrap();
}

/// Did `name` have `peak` steps at once?
fn full(name: &str, peak: i32) -> bool {
    let (mut now, mut most) = (0, 0);
    for l in fs::read_to_string(dir().join("log")).unwrap().lines() {
        let mut w = l.split(' ');
        let sign = if w.next() == Some("+") { 1 } else { -1 };
        if w.next() == Some(name) {
            now += sign;
            most = most.max(now);
        }
    }
    most >= peak
}

/// One step, in a process of its own.
fn step(name: &str, peak: i32) {
    let me = std::process::id();
    log(&format!("+ {name} {me}\n"));
    for _ in 0..600 {
        if full(name, peak) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(30));
    log(&format!("- {name} {me}\n"));
}

struct Work {
    name: String,
    steps: usize,
    peak: String,
    next: AtomicUsize,
}

impl Work {
    /// Take one of the steps. Another build with this name may have taken it.
    fn claim(&self) -> bool {
        loop {
            let n = self.next.fetch_add(1, Ordering::Relaxed);
            if n >= self.steps {
                return false;
            }
            if fs::create_dir(dir().join(format!("{}.{n}", self.name))).is_ok() {
                return true;
            }
        }
    }

    fn step(&self) {
        let me = std::env::current_exe().unwrap();
        assert!(Command::new(me).args(["step", &self.name, &self.peak]).status().unwrap().success());
    }
}

fn steps(args: &[String]) {
    let work = Arc::new(Work {
        name: args[0].clone(),
        steps: args[1].parse().unwrap(),
        peak: args[2].clone(),
        next: AtomicUsize::new(0),
    });
    let wait: f64 = args.get(3).map_or(0.1, |w| w.parse().unwrap());
    let flags = std::env::var("CARGO_MAKEFLAGS").unwrap();
    let pipe = flags.rsplit("fifo:").next().unwrap();
    let mut open = OpenOptions::new();
    open.read(true).write(true);
    if wait < 1.0 {
        open.custom_flags(libc::O_NONBLOCK);
    }
    let pipe = Arc::new(open.open(pipe).unwrap());
    let mut all = Vec::new();
    let own = work.clone();
    all.push(std::thread::spawn(move || {
        while own.claim() {
            own.step();
        }
    }));
    // Like cargo, it does not wait for a byte when no work is left.
    let last = dir().join(format!("{}.{}", work.name, work.steps - 1));
    while !last.exists() {
        if wait < 1.0 {
            let mut p = libc::pollfd { fd: pipe.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            unsafe { libc::poll(&mut p, 1, (wait * 1000.0) as i32) };
        }
        // With a long wait it sleeps here, as cargo does.
        if !matches!((&*pipe).read(&mut [0]), Ok(1)) {
            continue;
        }
        if !work.claim() {
            (&*pipe).write_all(b"+").unwrap();
            break;
        }
        let (work, pipe) = (work.clone(), pipe.clone());
        all.push(std::thread::spawn(move || {
            work.step();
            (&*pipe).write_all(b"+").unwrap();
        }));
        all.retain(|t| !t.is_finished());
    }
    all.into_iter().for_each(|t| t.join().unwrap());
}

fn ints(most: usize, code: i32) -> ! {
    static SEEN: AtomicUsize = AtomicUsize::new(0);
    extern "C" fn count(_: libc::c_int) {
        SEEN.fetch_add(1, Ordering::SeqCst);
    }
    let handler: extern "C" fn(libc::c_int) = count;
    unsafe { libc::signal(libc::SIGINT, handler as libc::sighandler_t) };
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    assert_eq!(line, "hello\n");
    fs::write(dir().join("up"), "").unwrap();
    let mut written = 0;
    while written < most {
        if written < SEEN.load(Ordering::SeqCst) {
            written += 1;
            let mut f = OpenOptions::new().create(true).append(true).open(dir().join("ints")).unwrap();
            f.write_all(b"x\n").unwrap();
        } else {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    std::process::exit(code)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("steps") => return steps(&args[1..]),
        Some("step") => return step(&args[1], args[2].parse().unwrap()),
        Some("ints") => ints(args[1].parse().unwrap(), args[2].parse().unwrap()),
        Some("server") => assert!(unsafe { libc::setsid() } > 0),
        _ => {}
    }
    std::thread::sleep(Duration::from_secs(600));
}
