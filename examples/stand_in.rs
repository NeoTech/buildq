//! For the tests only: a stand-in for a build, where the shell of the system
//! cannot do what tests/builds.rs needs (bash on macOS is version 3.2, and
//! Windows has none).
//!
//! - `steps NAME STEPS PEAK [WAIT]` does the same as `STEPS` in tests/builds.rs.
//! - `server` makes its own session, as a server does, and sleeps.
//! - With PEAK in the environment and a compiler as the first argument, it does
//!   the same as `WRAPPER` in tests/builds.rs.
//! - The small ones for Windows are in `windows` below.
//! - `ints N CODE` reads `hello`, then writes a line for each SIGINT, and ends with
//!   CODE after N of them.
//! - Anything else sleeps.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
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
    let jobs = Arc::new(Jobs::open(flags.rsplit("--jobserver-auth=").next().unwrap()));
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
        // With a long wait it sleeps here, as cargo does.
        if !jobs.take(Duration::from_secs_f64(wait)) {
            continue;
        }
        if !work.claim() {
            jobs.put();
            break;
        }
        let (work, jobs) = (work.clone(), jobs.clone());
        all.push(std::thread::spawn(move || {
            work.step();
            jobs.put();
        }));
        all.retain(|t| !t.is_finished());
    }
    all.into_iter().for_each(|t| t.join().unwrap());
}

/// The client side of a job server.
#[cfg(unix)]
struct Jobs(fs::File);

#[cfg(unix)]
impl Jobs {
    fn open(auth: &str) -> Jobs {
        Jobs(OpenOptions::new().read(true).write(true).open(auth.strip_prefix("fifo:").unwrap()).unwrap())
    }

    /// Sleeps in read() when the wait is long, as cargo does.
    fn take(&self, wait: Duration) -> bool {
        use std::io::Read;
        use std::os::fd::AsRawFd;
        if wait < Duration::from_secs(1) {
            let mut p = libc::pollfd { fd: self.0.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            unsafe { libc::fcntl(self.0.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
            unsafe { libc::poll(&mut p, 1, wait.as_millis() as i32) };
        }
        matches!((&self.0).read(&mut [0]), Ok(1))
    }

    fn put(&self) {
        (&self.0).write_all(b"+").unwrap();
    }
}

#[cfg(windows)]
struct Jobs(usize);

#[cfg(windows)]
impl Jobs {
    fn open(auth: &str) -> Jobs {
        use windows_sys::Win32::System::Threading::*;
        let name: Vec<u16> = auth.encode_utf16().chain([0]).collect();
        let s = unsafe { OpenSemaphoreW(SYNCHRONIZATION_SYNCHRONIZE | SEMAPHORE_MODIFY_STATE, 0, name.as_ptr()) };
        assert!(!s.is_null(), "{auth}: {}", std::io::Error::last_os_error());
        Jobs(s as usize)
    }

    fn take(&self, wait: Duration) -> bool {
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        unsafe { WaitForSingleObject(self.0 as _, wait.as_millis() as u32) == 0 }
    }

    fn put(&self) {
        use windows_sys::Win32::System::Threading::ReleaseSemaphore;
        assert_ne!(unsafe { ReleaseSemaphore(self.0 as _, 1, std::ptr::null_mut()) }, 0);
    }
}

/// Stands before the compiler: see WRAPPER in tests/builds.rs.
fn wrap(args: &[String]) -> i32 {
    let mut compiler = Command::new(&args[0]);
    compiler.args(&args[1..]);
    let part = args.windows(2).any(|w| w[0] == "--crate-name" && w[1].starts_with("part"));
    if !part {
        return compiler.status().unwrap().code().unwrap();
    }
    let (me, peak) = (std::process::id(), std::env::var("PEAK").unwrap().parse().unwrap());
    log(&format!("+ cargo {me}\n"));
    for _ in 0..600 {
        if full("cargo", peak) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let code = compiler.status().unwrap().code().unwrap();
    log(&format!("- cargo {me}\n"));
    code
}

#[cfg(unix)]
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

#[cfg(unix)]
fn special(args: &[String]) {
    match args[0].as_str() {
        "server" => assert!(unsafe { libc::setsid() } > 0),
        "ints" => ints(args[1].parse().unwrap(), args[2].parse().unwrap()),
        _ => {}
    }
}

/// What the tests for Windows need, where a unix test asks the shell.
#[cfg(windows)]
#[allow(clippy::zombie_processes)] // Windows has none.
fn special(args: &[String]) {
    use std::process::{exit, Stdio};
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    static CODE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
    unsafe extern "system" fn answer(_: u32) -> i32 {
        match CODE.load(Ordering::SeqCst) {
            0 => 1,
            code => exit(code),
        }
    }
    let child = |args: &[&str]| {
        let mut c = Command::new(std::env::current_exe().unwrap());
        c.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap()
    };
    match args[0].as_str() {
        "pass" => {
            std::io::copy(&mut std::io::stdin(), &mut std::io::stdout()).unwrap();
            std::io::stdout().write_all(format!("{}|{}|", args[1], args[2]).as_bytes()).unwrap();
            std::io::stderr().write_all(b"err\n").unwrap();
            exit(42);
        }
        "exit" => exit(args[1].parse().unwrap()),
        "touch" => {
            fs::write(dir().join("up"), "").unwrap();
            exit(0);
        }
        // Take so many MiB and use them.
        "eat" => {
            let mut all: Vec<Vec<u8>> = Vec::new();
            for _ in 0..args[1].parse::<usize>().unwrap() {
                let mut v = Vec::new();
                if v.try_reserve_exact(1 << 20).is_err() {
                    exit(3);
                }
                v.resize(1 << 20, 1);
                all.push(v);
            }
            exit(i32::from(all.iter().any(|v| v[4096] != 1)));
        }
        // Has an answer to Ctrl-Break, and a helper that has none.
        "answers" => {
            CODE.store(args[1].parse().unwrap(), Ordering::SeqCst);
            unsafe { SetConsoleCtrlHandler(Some(answer), 1) };
            let _helper = child(&["deaf"]);
            fs::write(dir().join("up"), "").unwrap();
        }
        "deaf" => {
            unsafe { SetConsoleCtrlHandler(Some(answer), 1) };
            fs::write(dir().join("pid"), std::process::id().to_string()).unwrap();
        }
        "starts-server" => {
            let server = child(&["server"]).id();
            fs::write(dir().join("pid"), format!("{server}\n")).unwrap();
            if args[1] == "end" {
                exit(0);
            }
        }
        _ => {}
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let is = |name: &str| args.first().is_some_and(|a| a == name);
    if is("steps") {
        return steps(&args[1..]);
    }
    if is("step") {
        return step(&args[1], args[2].parse().unwrap());
    }
    if std::env::var_os("PEAK").is_some()
        && args.first().and_then(|a| Path::new(a).file_stem()).is_some_and(|n| n == "rustc")
    {
        std::process::exit(wrap(&args));
    }
    if !args.is_empty() {
        special(&args);
    }
    std::thread::sleep(Duration::from_secs(600));
}
