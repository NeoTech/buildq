//! One build, from the queue to its end.
//!
//! buildq is two processes. The *front* is the one that the user started; it
//! passes signals on and ends the way the build ended. Its child, the *keeper*,
//! waits in the queue, holds the locks and starts the command. If one of the two
//! is killed, the other one cleans up: no compiler runs on without its locks.

use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::pool::Pool;
use crate::settings::Live;
use crate::state::{blocked_by_order, key_hash, Blocked, Phase, Shared, SLOTS};
use crate::sys::{self, Exit};
use crate::{log, say};

/// Names the build that a process belongs to: `<record>:<sequence number>`.
const RUN_VAR: &str = "BUILDQ_RUN";
pub const EXEC_ARG: &str = "__buildq-exec";

/// Exit codes of buildq itself, the same as those of `env` and `timeout`.
pub const FAILED: i32 = 125;
const NOT_RUNNABLE: i32 = 126;
const NOT_FOUND: i32 = 127;

/// Do not talk about waits that are shorter than this.
const QUIET_WAIT: Duration = Duration::from_millis(500);
const REMIND: Duration = Duration::from_secs(60);
/// On a loaded machine the owner of the internal lock may be slow. Only a long
/// time means that it is frozen.
const LOCK_IS_ODD: Duration = Duration::from_secs(5);
/// A build needs some seconds until its memory shows in the numbers.
const YOUNG_MS: u64 = 10_000;
/// Leftover processes get this long to react to SIGTERM.
const GRACE: Duration = Duration::from_secs(2);

pub struct Job {
    pub first: bool,
    pub key: Option<String>,
    pub command: Vec<OsString>,
}

// ---- the front ---------------------------------------------------------------

pub fn run(cfg: &Config, job: &Job) -> Result<Exit, String> {
    if inside_a_run(cfg) {
        // The outer build has its place and its threads. A second place could
        // wait for the first one for ever.
        return Err(exec_plain(&job.command));
    }
    let signals = sys::Signals::take().map_err(|e| format!("signals: {e}"))?;
    let (life, hold) = sys::pipe().map_err(|e| format!("pipe: {e}"))?;
    sys::become_subreaper();
    let keeper = match sys::fork().map_err(|e| format!("fork: {e}"))? {
        Some(pid) => pid,
        None => {
            drop(hold);
            let exit = keep(cfg, job, &life, signals.old_mask).unwrap_or_else(|e| {
                say(&e);
                Exit::Code(FAILED)
            });
            sys::end_like(exit)
        }
    };
    drop(life);
    loop {
        sys::poll([signals.as_raw_fd()], 60_000);
        while let Some(s) = signals.next() {
            // The terminal tells the whole group itself.
            if s.number != libc::SIGCHLD && s.from_process {
                sys::kill(keeper, s.number);
            }
        }
        loop {
            match sys::reap() {
                Ok(Some((pid, exit))) if pid == keeper => {
                    if let Exit::Signal(_) = exit {
                        stop_leftovers(None);
                    }
                    drop(hold);
                    return Ok(exit);
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(e) => return Err(format!("lost the build: {e}")),
            }
        }
    }
}

fn inside_a_run(cfg: &Config) -> bool {
    let Ok(v) = std::env::var(RUN_VAR) else {
        return false;
    };
    // The variable can outlive its build, in a server or a terminal that the
    // build started. Only a living build counts.
    let Some((slot, seq)) = v.split_once(':') else {
        return false;
    };
    Shared::look(&cfg.dir).is_some_and(|s| {
        s.others(None)
            .iter()
            .any(|(i, r)| r.phase == Phase::Running && i.to_string() == slot && r.seq.to_string() == seq)
    })
}

/// Become the command. Returns only when that failed.
fn exec_plain(command: &[OsString]) -> String {
    let Some((prog, args)) = command.split_first() else {
        return "no command".into();
    };
    let e = Command::new(prog).args(args).exec();
    cannot_run(prog, &e);
    sys::end_like(Exit::Code(code_for(&e)))
}

fn cannot_run(prog: &OsStr, e: &io::Error) {
    say(&format!("cannot run {}: {e}", prog.to_string_lossy()));
}

fn code_for(e: &io::Error) -> i32 {
    if e.kind() == io::ErrorKind::NotFound {
        NOT_FOUND
    } else {
        NOT_RUNNABLE
    }
}

// ---- the keeper --------------------------------------------------------------

fn keep(cfg: &Config, job: &Job, front: &File, old_mask: u64) -> Result<Exit, String> {
    let mut live = Live::new(cfg.clone(), None);
    sys::become_subreaper();
    let signals = sys::Signals::take().map_err(|e| format!("signals: {e}"))?;
    let shared = Shared::open(&cfg.dir)?;
    let arrived = Instant::now();
    let text = show_command(&job.command);
    let mut told = Told::new();

    // Get a place in the table.
    let key = job.key.as_deref().map_or(0, key_hash);
    let (slot, record) = loop {
        let why = match shared.lock().map_err(|e| format!("lock: {e}"))? {
            Some(g) => match shared.join(&g, job.first, key).map_err(|e| format!("state: {e}"))? {
                Some(place) => break place,
                None => (0, format!("all {SLOTS} places are taken")),
            },
            None => (NO_LOCK, FROZEN.to_string()),
        };
        told.waiting(why);
        if let Some(exit) = stop_while_waiting(&signals, front, 200) {
            return Ok(exit);
        }
    };
    let result = (|| {
        let _ = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(shared.command_path(slot))
            .and_then(|mut f| {
                let key = job.key.as_deref().unwrap_or("").replace(char::is_control, " ");
                f.write_all(format!("{text}\n{key}\n").as_bytes())
            });
        let mut pool = Pool::new(&shared, slot, record, cfg)
            .map_err(|e| format!("cannot make the job server in {}: {e}", cfg.dir.display()))?;
        if let Some(exit) = wait_for_turn(&mut live, job, &shared, slot, &mut pool, &signals, front, &mut told)? {
            return Ok(exit);
        }
        let waited = arrived.elapsed();
        told.started(waited);
        let started = Instant::now();
        let exit = run_command(&mut live, job, &mut pool, slot, &signals, front, old_mask)?;
        if let Some(path) = &cfg.log {
            if let Err(e) = log::append(path, waited, started.elapsed(), exit, job.key.as_deref(), &text) {
                say(&format!("cannot write the log {}: {e}", path.display()));
            }
        }
        Ok(exit)
    })();
    shared.leave(slot);
    result
}

const PAUSED: &str = "buildq is paused, no new build starts (go on: `buildq set paused off`, or p in `buildq top`)";
const NO_LOCK: u8 = 1;
const FROZEN: &str = "another buildq process holds the internal lock; is one frozen? (see buildq --status)";

/// Wait a little. Some(..) when we should give up.
fn stop_while_waiting(signals: &sys::Signals, front: &File, ms: u64) -> Option<Exit> {
    let [_, gone] = sys::poll([signals.as_raw_fd(), front.as_raw_fd()], ms);
    if gone {
        return Some(Exit::Signal(libc::SIGKILL));
    }
    std::iter::from_fn(|| signals.next()).find(|s| s.number != libc::SIGCHLD).map(|s| Exit::Signal(s.number))
}

#[allow(clippy::too_many_arguments)]
fn wait_for_turn(
    live: &mut Live,
    job: &Job,
    shared: &Shared,
    slot: usize,
    pool: &mut Pool,
    signals: &sys::Signals,
    front: &File,
    told: &mut Told,
) -> Result<Option<Exit>, String> {
    let is_stopped = |pid| sys::stat(pid).is_some_and(|s| matches!(s.state, 'T' | 't'));
    let name = |s: usize| {
        let pid = shared.others(None).iter().find(|(i, _)| *i == s).map_or(0, |(_, r)| r.pid);
        let (command, _) = shared.command_and_key(s);
        let short: String = command.chars().take(60).collect();
        let dots = if short.len() < command.len() { "..." } else { "" };
        format!("{short}{dots} (pid {pid})")
    };
    pool.configure(&live.cfg, false);
    loop {
        if live.look() {
            pool.configure(&live.cfg, live.error.is_some());
        }
        let cfg = &live.cfg;
        pool.drain_events();
        let mut only_thread = false;
        let why = match shared.lock().map_err(|e| format!("lock: {e}"))? {
            None => (NO_LOCK, FROZEN.to_string()),
            Some(_guard) => {
                let others = shared.others(Some(slot));
                let running: Vec<_> = others.iter().filter(|(_, r)| r.phase == Phase::Running).collect();
                let now = sys::now_ms();
                let young = running.iter().filter(|(_, r)| now.saturating_sub(r.since) < YOUNG_MS).count();
                let need = cfg.min_free.saturating_mul(1 + young as u64);
                let order = blocked_by_order(pool.record(), &others, &is_stopped);
                match order {
                    _ if cfg.paused => (7, PAUSED.into()),
                    Some(Blocked::Key(s)) => {
                        (2, format!("key `{}` is in use by {}", job.key.as_deref().unwrap_or(""), name(s)))
                    }
                    Some(Blocked::Behind(s, n)) => (3, format!("{n} ahead in the queue, next is {}", name(s))),
                    None if running.len() >= cfg.max_runs => {
                        (4, format!("running builds: {}, limit {}", running.len(), cfg.max_runs))
                    }
                    None => match available_memory(&cfg.meminfo) {
                        Some(free) if free < need => {
                            (5, format!("{} of memory available, {} needed", gib(free), gib(need)))
                        }
                        // Unreadable numbers do not stop the work.
                        _ => {
                            if pool.start().map_err(|e| format!("state: {e}"))? {
                                return Ok(None);
                            }
                            only_thread = true;
                            (6, format!("all {} threads are in use", cfg.threads))
                        }
                    },
                }
            }
        };
        pool.set_hungry(only_thread);
        told.waiting(why);
        let [ino, _] = pool.fds();
        sys::poll([signals.as_raw_fd(), front.as_raw_fd(), ino], pool.tick().min(500));
        if let Some(exit) = stop_while_waiting(signals, front, 0) {
            return Ok(Some(exit));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_command(
    live: &mut Live,
    job: &Job,
    pool: &mut Pool,
    slot: usize,
    signals: &sys::Signals,
    front: &File,
    old_mask: u64,
) -> Result<Exit, String> {
    // The limits of the scope and the start itself use the values of this moment.
    let cfg = live.cfg.clone();
    let cfg = &cfg;
    let auth = format!("-j{} --jobserver-auth=fifo:{}", cfg.threads, pool.fifo_path.display());
    let mut env = vec![(RUN_VAR, format!("{slot}:{}", pool.record().seq)), ("CARGO_MAKEFLAGS", auth.clone())];
    if cfg.makeflags {
        env.push(("MAKEFLAGS", format!(" {auth}")));
    }
    pool.balance();
    let child = match start_command(cfg, &job.command, &env, old_mask)? {
        Started::Running(pid) => pid,
        Started::Failed(e) => {
            if let Some(prog) = job.command.first() {
                cannot_run(prog, &e);
            }
            return Ok(Exit::Code(code_for(&e)));
        }
    };

    let mut told_to_stop = false;
    let mut last: Option<(i32, Instant)> = None;
    let mut wait = 0;
    let mut told_brake = false;
    loop {
        let [ino, caught] = pool.fds();
        let [_, gone, ..] = sys::poll([signals.as_raw_fd(), front.as_raw_fd(), ino, caught], wait);
        if gone {
            // The front was killed. Nobody wants the result any more.
            sys::kill(child, libc::SIGKILL);
            stop_leftovers(None);
            return Ok(Exit::Signal(libc::SIGKILL));
        }
        while let Some(s) = signals.next() {
            if s.number == libc::SIGCHLD {
                continue;
            }
            told_to_stop |= sys::asks_to_stop(s.number);
            // `kill` to the whole group reaches us twice: directly and through
            // the front. Pass it on once.
            let again = last.is_some_and(|(n, t)| n == s.number && t.elapsed().as_millis() < 200);
            if s.from_process && !again {
                last = Some((s.number, Instant::now()));
                sys::kill(child, s.number);
            }
        }
        while let Ok(Some((pid, exit))) = sys::reap() {
            if pid == child {
                if let (false, true, Some(max), Exit::Signal(libc::SIGKILL | libc::SIGTERM)) =
                    (told_to_stop, cfg.scope, cfg.memory_max, exit)
                {
                    say(&format!("something ended the build; perhaps it needed more than memory_max ({})", gib(max)));
                }
                if told_to_stop || matches!(exit, Exit::Signal(_)) {
                    stop_leftovers(Some(GRACE));
                }
                return Ok(exit);
            }
        }
        pool.drain_events();
        if live.look() {
            pool.configure(&live.cfg, live.error.is_some());
        }
        wait = pool.balance();
        if pool.record().braked && !told_brake {
            told_brake = true;
            say("the disk or the memory is overloaded; no new threads for this build until that ends");
        }
    }
}

/// End what an interrupted build left behind. Processes that made their own
/// session (servers such as sccache do that) are not part of the build.
fn stop_leftovers(grace: Option<Duration>) {
    let me = std::process::id() as i32;
    let Some(session) = sys::stat(me).map(|s| s.session) else {
        return;
    };
    let begin = Instant::now();
    let mut asked = false;
    while begin.elapsed() < GRACE * 3 {
        while let Ok(Some(_)) = sys::reap() {}
        let left: Vec<i32> = sys::descendants(me).iter().filter(|s| s.session == session).map(|s| s.pid).collect();
        if left.is_empty() {
            return;
        }
        let hard = grace.is_none_or(|g| begin.elapsed() >= g);
        if hard || !asked {
            asked = true;
            for pid in left {
                sys::kill(pid, if hard { libc::SIGKILL } else { libc::SIGTERM });
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    say("some processes of the build did not end");
}

// ---- starting the command ----------------------------------------------------

enum Started {
    Running(i32),
    Failed(io::Error),
}

const HAS_CPU: u8 = 1;
const HAS_MEMORY: u8 = 2;

fn start_command(cfg: &Config, command: &[OsString], env: &[(&str, String)], old_mask: u64) -> Result<Started, String> {
    let fail = |e: io::Error| format!("cannot start a process: {e}");
    if cfg.scope {
        let errors = sys::memfd().map_err(fail)?;
        let mut c = Command::new("systemd-run");
        c.args(["--user", "--scope", "--collect", "--quiet", "--description=buildq"]);
        c.arg("-p").arg(format!("CPUWeight={}", cfg.cpu_weight));
        let limits = [("MemoryHigh", cfg.memory_high), ("MemoryMax", cfg.memory_max), ("MemorySwapMax", cfg.swap_max)];
        for (name, bytes) in limits {
            if let Some(bytes) = bytes {
                c.arg("-p").arg(format!("{name}={bytes}"));
            }
        }
        c.arg("--").arg(format!("/proc/{}/exe", std::process::id()));
        c.stderr(errors.try_clone().map_err(fail)?);
        match launch(c, command, env, old_mask, true) {
            Ok(Launch::Up(started, flags)) => {
                let missing = match (flags & HAS_CPU != 0, flags & HAS_MEMORY != 0) {
                    (true, true) => return Ok(started),
                    (false, true) => "processor weight",
                    (true, false) => "memory limit",
                    (false, false) => "processor weight and memory limit",
                };
                say(&format!("no {missing} for this build: systemd does not allow it to this user"));
                return Ok(started);
            }
            Ok(Launch::No) => {
                let why = first_line(errors);
                say(&format!("no processor weight and memory limit for this build: {why}"));
            }
            Err(e) => {
                say(&format!("no processor weight and memory limit for this build: systemd-run: {e}"));
            }
        }
    }
    match launch(Command::new("/proc/self/exe"), command, env, old_mask, false).map_err(fail)? {
        Launch::Up(started, _) => Ok(started),
        Launch::No => Err("the new process ended before it could start the command".into()),
    }
}

fn first_line(mut f: File) -> String {
    let mut s = String::new();
    let _ = f.rewind().and_then(|_| f.read_to_string(&mut s));
    match s.lines().next() {
        Some(l) => l.to_string(),
        None => "systemd-run did not answer".into(),
    }
}

enum Launch {
    /// Our helper came up; the byte says which limits its cgroup has.
    Up(Started, u8),
    No,
}

/// Run `c` with our helper (see `exec_helper`) behind it. The helper reports
/// through a pipe, so we know if it was systemd-run or the command that failed.
/// The command travels in a memory file, because systemd-run would change some
/// characters (`$`) in arguments.
fn launch(
    mut c: Command,
    command: &[OsString],
    env: &[(&str, String)],
    old_mask: u64,
    scoped: bool,
) -> io::Result<Launch> {
    let (mut report, tell) = sys::pipe()?;
    let mut args = sys::memfd()?;
    for a in command {
        args.write_all(a.as_bytes())?;
        args.write_all(&[0])?;
    }
    args.rewind()?;
    let stderr = sys::dup_stderr().ok();
    let err_fd = stderr.as_ref().map_or(-1, |f| f.as_raw_fd());
    let mut keep = vec![tell.as_raw_fd(), args.as_raw_fd()];
    keep.extend(stderr.as_ref().map(|f| f.as_raw_fd()));
    c.arg(EXEC_ARG);
    c.args([tell.as_raw_fd().to_string(), args.as_raw_fd().to_string(), err_fd.to_string()]);
    c.arg(old_mask.to_string());
    c.arg(if scoped { "scoped" } else { "plain" });
    c.envs(env.iter().map(|(k, v)| (k, v)));
    if !scoped {
        c.stderr(Stdio::inherit());
    }
    sys::prepare_child(&mut c, keep);
    let pid = c.spawn()?.id() as i32;
    drop((tell, args, stderr));

    let mut got = Vec::new();
    let begin = Instant::now();
    loop {
        // A user manager that hangs must not hang the build. Once the helper
        // is up, exec follows at once.
        let up = !got.is_empty();
        let left = Duration::from_secs(15).saturating_sub(begin.elapsed());
        if !up && left.is_zero() {
            sys::kill(pid, libc::SIGKILL);
            break;
        }
        if let [true] = sys::poll([report.as_raw_fd()], if up { 1000 } else { left.as_millis() as u64 }) {
            let mut b = [0u8; 16];
            match report.read(&mut b) {
                Ok(n) if n > 0 => got.extend(b.iter().take(n)),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                _ => break,
            }
        }
    }
    let gone = || {
        // Collect it, so that it is not taken for the command later.
        while let Err(_) | Ok(None) = sys::reap() {
            if sys::stat(pid).is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    let Some(flags) = got.first().copied() else {
        gone();
        return Ok(Launch::No);
    };
    if let Some(code) = got.get(1..5).and_then(|b| <[u8; 4]>::try_from(b).ok()) {
        gone();
        let e = io::Error::from_raw_os_error(i32::from_ne_bytes(code));
        return Ok(Launch::Up(Started::Failed(e), flags));
    }
    Ok(Launch::Up(Started::Running(pid), flags))
}

/// The helper: runs inside the new scope, reports, and becomes the command.
pub fn exec_helper(args: &[OsString]) -> Exit {
    let num = |i: usize| args.get(i).and_then(|a| a.to_str()).and_then(|a| a.parse::<u64>().ok());
    let fd = |i: usize| num(i).and_then(|n| sys::adopt_fd(RawFd::try_from(n).ok()?));
    let (Some(mut tell), Some(mut file)) = (fd(0), fd(1)) else {
        say("this option is for buildq itself");
        return Exit::Code(FAILED);
    };
    if let Some(err) = fd(2) {
        sys::restore_stderr(&err);
    }
    let scoped = args.get(4).is_some_and(|a| a == "scoped");
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() || tell.write_all(&[if scoped { limits() } else { 0 }]).is_err() {
        return Exit::Code(FAILED);
    }
    bytes.pop();
    let mut words = bytes.split(|b| *b == 0).map(|w| OsString::from_vec(w.to_vec()));
    let mut c = Command::new(words.next().unwrap_or_default());
    c.args(words);
    sys::set_mask(num(3).unwrap_or(0));
    let e = c.exec();
    let _ = tell.write_all(&e.raw_os_error().unwrap_or(libc::EINVAL).to_ne_bytes());
    Exit::Code(code_for(&e))
}

/// systemd ignores limits that it may not set. Look if they are there.
fn limits() -> u8 {
    let group = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    let Some(path) = group.lines().find_map(|l| l.strip_prefix("0::/")) else {
        return 0;
    };
    let has = |f: &str| Path::new("/sys/fs/cgroup").join(path).join(f).exists();
    let cpu = if has("cpu.weight") { HAS_CPU } else { 0 };
    cpu | if has("memory.max") { HAS_MEMORY } else { 0 }
}

// ---- small things ------------------------------------------------------------

/// Tells the user what we wait for: when the reason changes, and each minute.
struct Told {
    begin: Instant,
    last: Option<(u8, Instant)>,
    no_lock: Option<Instant>,
}

impl Told {
    fn new() -> Told {
        Told { begin: Instant::now(), last: None, no_lock: None }
    }

    fn waiting(&mut self, (kind, text): (u8, String)) {
        if kind != NO_LOCK {
            self.no_lock = None;
        } else if self.no_lock.get_or_insert_with(Instant::now).elapsed() < LOCK_IS_ODD {
            return;
        }
        let news = match self.last {
            None => self.begin.elapsed() >= QUIET_WAIT,
            Some((k, at)) => (k != kind && at.elapsed() >= QUIET_WAIT) || at.elapsed() >= REMIND,
        };
        if news {
            self.last = Some((kind, Instant::now()));
            say(&format!("waiting: {text}"));
        }
    }

    fn started(&self, waited: Duration) {
        if self.last.is_some() {
            say(&format!("started after {:.1} s", waited.as_secs_f64()));
        }
    }
}

pub fn available_memory(meminfo: &Path) -> Option<u64> {
    let text = std::fs::read_to_string(meminfo).ok()?;
    let rest = text.lines().find_map(|l| l.strip_prefix("MemAvailable:"))?;
    rest.split_whitespace().next()?.parse::<u64>().ok()?.checked_mul(1024)
}

pub fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64)
}

/// The command on one line, for people.
fn show_command(command: &[OsString]) -> String {
    let words: Vec<String> = command
        .iter()
        .map(|w| {
            let w: String = w.to_string_lossy().chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
            if w.is_empty() || w.contains(' ') {
                format!("'{w}'")
            } else {
                w
            }
        })
        .collect();
    words.join(" ")
}
