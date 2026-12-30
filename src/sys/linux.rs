//! Linux: /proc, inotify, signalfd, child subreapers and systemd scopes.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::unix::{c_path, check, kill, mask_change, pipe, poll, reap, Sender, FORWARD};
use super::{code_for, Bounds, Exit, JobServer, Process, Wake};
use crate::brake::{self, Pressure};
use crate::run::{gib, FAILED};
use crate::say;

// ---- the machine -----------------------------------------------------------

/// Can this system tell how much work waits for the disk?
#[cfg(feature = "tui")]
pub const MEASURES_DISK: bool = true;

/// Why a setting does nothing on this system.
pub fn no_effect(_setting: &str) -> Option<&'static str> {
    None
}

/// The `n` processors of `all` that the fewest `others` use, so that builds stand
/// on top of each other only when there is no free place left.
fn least_used(all: &[usize], n: usize, others: &[Vec<usize>]) -> Vec<usize> {
    let mut all = all.to_vec();
    all.sort_by_key(|c| others.iter().filter(|o| o.contains(c)).count());
    all.truncate(n);
    all
}

/// The processors that a process may use; 0 is this thread.
fn processors_of(pid: i32) -> io::Result<Vec<usize>> {
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    check(unsafe { libc::sched_getaffinity(pid, SET, &mut set) })?;
    Ok((0..SET * 8).filter(|c| unsafe { libc::CPU_ISSET(*c, &set) }).collect())
}

/// What a container must be told so that it gets no more than this thread: the
/// user, who then owns the new files, and the processors.
pub fn box_limits() -> Option<Vec<String>> {
    let mut limits = vec![unsafe { format!("--user={}:{}", libc::geteuid(), libc::getegid()) }];
    if let Ok(all) = processors_of(0) {
        let all: Vec<String> = all.iter().map(usize::to_string).collect();
        limits.push(format!("--cpuset-cpus={}", all.join(",")));
    }
    Some(limits)
}

const SET: usize = std::mem::size_of::<libc::cpu_set_t>();

/// From now on this thread and what it starts see only `n` processors. `others`
/// are the builds that run.
pub fn use_processors(n: usize, others: &[i32]) -> io::Result<()> {
    // A caller may have fewer already (taskset); stay inside of those.
    let all = processors_of(0)?;
    if all.len() <= n {
        return Ok(());
    }
    // One that ended just now uses nothing.
    let others: Vec<_> = others.iter().filter_map(|pid| processors_of(*pid).ok()).collect();
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    for c in least_used(&all, n, &others) {
        unsafe { libc::CPU_SET(c, &mut set) };
    }
    check(unsafe { libc::sched_setaffinity(0, SET, &set) }).map(|_| ())
}

pub(super) const SIGNALS: i32 = 64;
pub(super) const BOOT_CLOCK: libc::clockid_t = libc::CLOCK_BOOTTIME;

/// A number of /proc/meminfo or of a file like it, in bytes.
fn meminfo(file: &Path, name: &str) -> Option<u64> {
    let text = std::fs::read_to_string(file).ok()?;
    super::memory_line(&text, name)
}

pub fn total_memory() -> Option<u64> {
    meminfo(Path::new("/proc/meminfo"), "MemTotal:")
}

pub fn available_memory() -> Option<u64> {
    meminfo(Path::new("/proc/meminfo"), "MemAvailable:")
}

/// Of the hottest drive, in degrees Celsius.
pub fn disk_temperature() -> Option<f64> {
    brake::read_sensors(Path::new("/sys/class/hwmon"))
}

/// Disk and memory.
pub fn pressure() -> [Option<Pressure>; 2] {
    brake::read_files(Path::new("/proc/pressure"))
}

/// See `ProcessorTimes`.
pub fn processor_times() -> Option<super::ProcessorTimes> {
    super::processor_lines(&std::fs::read_to_string("/proc/stat").ok()?)
}

/// The load averages of 1, 5 and 15 minutes.
pub fn load() -> Option<[f64; 3]> {
    super::load_line(&std::fs::read_to_string("/proc/loadavg").ok()?)
}

/// Several sockets of one machine get the same port, and each hears a broadcast.
#[cfg(feature = "cluster")]
pub(super) const SHARE_A_PORT: &[libc::c_int] = &[libc::SO_REUSEADDR];

/// The folder that the system makes for the running programs of this user.
pub(super) fn run_folder() -> Option<PathBuf> {
    Some(PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() }))).filter(|r| r.is_dir())
}

// ---- descriptors -----------------------------------------------------------

pub(super) fn raw_pipe() -> io::Result<[RawFd; 2]> {
    let mut fds = [0; 2];
    check(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) })?;
    Ok(fds)
}

fn memfd() -> io::Result<File> {
    let fd = check(unsafe { libc::memfd_create(c"buildq".as_ptr(), libc::MFD_CLOEXEC) })?;
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Take over a descriptor that the parent process left open for us, and close
/// it on exec. None when the number is not an open descriptor.
fn adopt_fd(fd: RawFd) -> Option<File> {
    if fd < 3 {
        return None;
    }
    check(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) }).ok()?;
    Some(unsafe { File::from_raw_fd(fd) })
}

fn restore_stderr(f: &File) {
    unsafe { libc::dup2(f.as_raw_fd(), 2) };
}

fn dup_stderr() -> io::Result<OwnedFd> {
    let fd = check(unsafe { libc::fcntl(2, libc::F_DUPFD_CLOEXEC, 3) })?;
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Wakes us when another build writes the state, or when our build takes a
/// thread from its job server or gives one back.
pub struct Watch {
    fd: OwnedFd,
    pipe: i32,
}

impl Watch {
    /// Look at the pool at least this often, even if nothing woke us.
    pub const TICK_MS: u64 = 1000;

    pub fn new(state: &Path, jobs: &JobServer) -> io::Result<Watch> {
        let fd = check(unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) })?;
        let mut w = Watch { fd: unsafe { OwnedFd::from_raw_fd(fd) }, pipe: -1 };
        // Written, or closed by a writer (also when the kernel closes it for a
        // process that was killed).
        w.add(state, libc::IN_MODIFY | libc::IN_CLOSE_WRITE)?;
        w.pipe = w.add(jobs.path(), libc::IN_MODIFY | libc::IN_ACCESS)?;
        Ok(w)
    }

    fn add(&self, p: &Path, mask: u32) -> io::Result<i32> {
        let c = c_path(p)?;
        check(unsafe { libc::inotify_add_watch(self.fd.as_raw_fd(), c.as_ptr(), mask) })
    }

    /// Empty the event queue; true if one of the events was for the job server.
    pub fn drain(&self) -> bool {
        let mut hit = false;
        let mut buf = [0u8; 4096];
        loop {
            let n = unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            let Some(mut rest) = usize::try_from(n).ok().and_then(|n| buf.get(..n)) else {
                return hit;
            };
            if rest.is_empty() {
                return hit;
            }
            // struct inotify_event: wd, mask, cookie, len, name[len]
            while let (Some(wd), Some(len)) = (rest.first_chunk::<4>(), rest.get(12..16)) {
                hit |= i32::from_ne_bytes(*wd) == self.pipe;
                let len = <[u8; 4]>::try_from(len).map_or(0, u32::from_ne_bytes) as usize;
                rest = rest.get(16 + len..).unwrap_or(&[]);
            }
        }
    }

    pub fn wake(&self) -> Wake {
        Wake(self.fd.as_raw_fd())
    }
}

/// Wait until the other side of a terminal is gone.
#[cfg(feature = "tui")]
pub(super) fn wait_for_hangup(fd: RawFd) {
    // No events: the kernel reports a hangup in any case.
    let mut p = libc::pollfd { fd, events: 0, revents: 0 };
    while unsafe { libc::poll(&mut p, 1, -1) } < 1 {
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return;
        }
    }
}

// ---- signals ---------------------------------------------------------------

pub(super) struct Signal {
    pub number: i32,
    pub from: Sender,
}

pub(super) struct Signals {
    fd: OwnedFd,
    /// The signal mask from before, one bit for each signal.
    old_mask: u64,
}

pub(super) enum Fork {
    Parent(i32),
    Child(Signals),
}

impl Signals {
    /// Block the forwarded signals and SIGCHLD, and read them from a descriptor.
    pub fn take() -> io::Result<Signals> {
        let mut all = FORWARD.to_vec();
        all.push(libc::SIGCHLD);
        let old_mask = mask_change(libc::SIG_BLOCK, &all);
        // A parent that ignores SIGCHLD would make our children vanish unseen.
        unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) };
        Ok(Signals { fd: Self::open(&all)?, old_mask })
    }

    fn open(all: &[i32]) -> io::Result<OwnedFd> {
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            for s in all {
                libc::sigaddset(&mut set, *s);
            }
            let fd = check(libc::signalfd(-1, &set, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK))?;
            Ok(OwnedFd::from_raw_fd(fd))
        }
    }

    pub fn next(&self) -> Option<Signal> {
        unsafe {
            let mut i: libc::signalfd_siginfo = std::mem::zeroed();
            let size = std::mem::size_of_val(&i);
            let n = libc::read(self.fd.as_raw_fd(), (&raw mut i).cast(), size);
            (n == size as isize).then_some(Signal {
                number: i.ssi_signo as i32,
                from: if i.ssi_code <= 0 { Sender::Process } else { Sender::Terminal },
            })
        }
    }

    pub fn wake(&self) -> Wake {
        Wake(self.fd.as_raw_fd())
    }

    /// Split this process in two. The child reads its own signals. Only call it
    /// while the process has one thread.
    pub fn fork(&self) -> io::Result<Fork> {
        let pid = check(unsafe { libc::fork() })?;
        if pid != 0 {
            return Ok(Fork::Parent(pid));
        }
        let old_mask = self.old_mask;
        Signals::take().map(|s| Fork::Child(Signals { old_mask, ..s }))
    }
}

fn set_mask(bits: u64) {
    let sigs: Vec<i32> = (1..SIGNALS).filter(|s| bits >> s & 1 == 1).collect();
    mask_change(libc::SIG_SETMASK, &sigs);
}

/// In a new process, before exec: SIGKILL when the thread that started it ends,
/// and no signal is blocked.
#[cfg(feature = "tui")]
pub(super) fn prepare_helper() {
    unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) };
    set_mask(0);
}

// ---- processes -------------------------------------------------------------

/// Some facts of a process.
struct Stat {
    pid: i32,
    name: String,
    state: char,
    ppid: i32,
    session: i32,
}

fn stat(pid: i32) -> Option<Stat> {
    let b = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    let s = String::from_utf8_lossy(&b);
    // The name in brackets can contain anything, also brackets.
    let (open, close) = (s.find('(')?, s.rfind(')')?);
    let name = s.get(open + 1..close)?.to_string();
    let mut f = s.get(close + 1..)?.split_whitespace();
    let state = f.next()?.chars().next()?;
    let ppid = f.next()?.parse().ok()?;
    let session = f.nth(1)?.parse().ok()?;
    Some(Stat { pid, name, state, ppid, session })
}

fn living() -> impl Iterator<Item = Stat> {
    std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| stat(e.file_name().to_str()?.parse().ok()?))
        .filter(|s| s.state != 'Z')
}

#[cfg_attr(not(feature = "tui"), allow(dead_code))]
pub fn processes() -> Vec<Process> {
    living().map(|s| Process { pid: s.pid, ppid: s.ppid, name: s.name }).collect()
}

/// Is it stopped, for example with Ctrl-Z?
pub fn is_stopped(pid: i32) -> bool {
    stat(pid).is_some_and(|s| matches!(s.state, 'T' | 't'))
}

/// The folder in which a process works.
pub fn folder_of(pid: i32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

/// All processes that came from this one. We are a child subreaper, so those
/// that lost their parent are still below us.
pub(super) struct Family;

impl Family {
    /// Children whose parent dies come to us from now on, not to init.
    pub fn new() -> Family {
        unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) };
        Family
    }

    pub fn add(&self, _pid: i32) {}

    /// The living ones, but not those that made their own session.
    pub fn living(&self) -> Vec<i32> {
        let me = std::process::id() as i32;
        let Some(session) = stat(me).map(|s| s.session) else {
            return Vec::new();
        };
        let mut left: Vec<Stat> = living().collect();
        let mut found: Vec<Stat> = Vec::new();
        loop {
            let (new, rest): (Vec<_>, Vec<_>) =
                left.into_iter().partition(|s| s.ppid == me || found.iter().any(|f| f.pid == s.ppid));
            if new.is_empty() {
                return found.iter().filter(|s| s.session == session).map(|s| s.pid).collect();
            }
            found.extend(new);
            left = rest;
        }
    }
}

// ---- starting the command ----------------------------------------------------

const EXEC_ARG: &str = "__buildq-exec";
const HAS_CPU: u8 = 1;
const HAS_MEMORY: u8 = 2;

/// buildq started by itself, for the start of a command.
pub fn helper(args: &[OsString]) -> Option<Exit> {
    let (_, rest) = args.split_first().filter(|(a, _)| *a == EXEC_ARG)?;
    Some(exec_helper(rest))
}

pub(super) fn start_command(
    bounds: Option<Bounds>,
    command: &[OsString],
    env: &[(&str, String)],
    signals: &Signals,
) -> Result<io::Result<i32>, String> {
    let old_mask = signals.old_mask;
    let fail = |e: io::Error| format!("cannot start a process: {e}");
    if let Some(bounds) = bounds {
        let errors = memfd().map_err(fail)?;
        let mut c = Command::new("systemd-run");
        c.args(["--user", "--scope", "--collect", "--quiet", "--description=buildq"]);
        c.arg("-p").arg(format!("CPUWeight={}", bounds.cpu_weight));
        let limits =
            [("MemoryHigh", bounds.memory_high), ("MemoryMax", bounds.memory_max), ("MemorySwapMax", bounds.swap_max)];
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

/// A word about a build that something killed.
pub(super) fn explain_kill(bounds: Option<Bounds>) {
    if let Some(max) = bounds.and_then(|b| b.memory_max) {
        say(&format!("something ended the build; perhaps it needed more than memory_max ({})", gib(max)));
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
    /// Our helper came up: the process, or why the command could not start. The
    /// byte says which limits its cgroup has.
    Up(io::Result<i32>, u8),
    No,
}

/// Before exec in the new process: ask the kernel to kill it when we die, and
/// leave the listed descriptors open.
fn prepare_child(cmd: &mut Command, keep: Vec<RawFd>) {
    let me = std::process::id() as i32;
    unsafe {
        cmd.pre_exec(move || {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0);
            if libc::getppid() != me {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            for fd in &keep {
                check(libc::fcntl(*fd, libc::F_SETFD, 0))?;
            }
            Ok(())
        });
    }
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
    let (mut report, tell) = pipe()?;
    let mut args = memfd()?;
    for a in command {
        args.write_all(a.as_bytes())?;
        args.write_all(&[0])?;
    }
    args.rewind()?;
    let stderr = dup_stderr().ok();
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
    prepare_child(&mut c, keep);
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
            kill(pid, libc::SIGKILL);
            break;
        }
        if let [true] = poll([report.as_raw_fd()], if up { 1000 } else { left.as_millis() as u64 }) {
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
        while let Err(_) | Ok(None) = reap() {
            if stat(pid).is_none() {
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
        return Ok(Launch::Up(Err(io::Error::from_raw_os_error(i32::from_ne_bytes(code))), flags));
    }
    Ok(Launch::Up(Ok(pid), flags))
}

/// The helper: runs inside the new scope, reports, and becomes the command.
fn exec_helper(args: &[OsString]) -> Exit {
    let num = |i: usize| args.get(i).and_then(|a| a.to_str()).and_then(|a| a.parse::<u64>().ok());
    let fd = |i: usize| num(i).and_then(|n| adopt_fd(RawFd::try_from(n).ok()?));
    let (Some(mut tell), Some(mut file)) = (fd(0), fd(1)) else {
        say("this option is for buildq itself");
        return Exit::with(FAILED);
    };
    if let Some(err) = fd(2) {
        restore_stderr(&err);
    }
    let scoped = args.get(4).is_some_and(|a| a == "scoped");
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() || tell.write_all(&[if scoped { limits() } else { 0 }]).is_err() {
        return Exit::with(FAILED);
    }
    bytes.pop();
    let mut words = bytes.split(|b| *b == 0).map(|w| OsString::from_vec(w.to_vec()));
    let mut c = Command::new(words.next().unwrap_or_default());
    c.args(words);
    set_mask(num(3).unwrap_or(0));
    let e = c.exec();
    let _ = tell.write_all(&e.raw_os_error().unwrap_or(libc::EINVAL).to_ne_bytes());
    Exit::with(code_for(&e))
}

/// Lets all processes in the scope of a build stand still (cgroup v2).
pub struct Freezer(PathBuf);

impl Freezer {
    /// None without a scope of its own: then others would stand still too.
    pub(super) fn of(pid: i32) -> Option<Freezer> {
        let group = group_of(&pid.to_string())?;
        let own = group.extension().is_some_and(|e| e == "scope") && Some(&group) != group_of("self").as_ref();
        (own && group.join("cgroup.freeze").exists()).then_some(Freezer(group))
    }

    pub fn freeze(&self, on: bool) -> io::Result<()> {
        std::fs::write(self.0.join("cgroup.freeze"), if on { "1" } else { "0" })
    }

    pub fn is_frozen(&self) -> bool {
        std::fs::read_to_string(self.0.join("cgroup.events")).is_ok_and(|t| t.lines().any(|l| l == "frozen 1"))
    }

    /// Does a program outside wait for a file that one of ours has locked? cargo
    /// locks its folders. If that program is a build, it would wait for ever.
    pub fn holds_up_others(&self) -> bool {
        let read = |p: &Path| std::fs::read_to_string(p).unwrap_or_default();
        let ours: Vec<i32> = read(&self.0.join("cgroup.procs")).lines().filter_map(|l| l.parse().ok()).collect();
        waits_for(&read(Path::new("/proc/locks")), &ours)
    }
}

/// In /proc/locks the ones that wait (`->`) stand below the lock that they wait for:
/// `1: FLOCK ADVISORY WRITE pid file from to`, `1: -> FLOCK ADVISORY WRITE pid ...`.
fn waits_for(locks: &str, ours: &[i32]) -> bool {
    let mut held = false;
    locks.lines().any(|l| {
        let mut words = l.split_whitespace().skip(1).peekable();
        let waits = words.next_if_eq(&"->").is_some();
        let mine = words.nth(3).and_then(|p| p.parse().ok()).is_some_and(|p: i32| ours.contains(&p));
        if !waits {
            held = mine;
        }
        waits && held && !mine
    })
}

fn group_of(pid: &str) -> Option<PathBuf> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    let path = text.lines().find_map(|l| l.strip_prefix("0::/"))?;
    Some(Path::new("/sys/fs/cgroup").join(path))
}

/// systemd ignores limits that it may not set. Look if they are there.
fn limits() -> u8 {
    let Some(group) = group_of("self") else {
        return 0;
    };
    let has = |f: &str| group.join(f).exists();
    let cpu = if has("cpu.weight") { HAS_CPU } else { 0 };
    cpu | if has("memory.max") { HAS_MEMORY } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::{least_used, waits_for};

    #[test]
    fn a_lock_that_another_program_waits_for() {
        let locks = "1: FLOCK  ADVISORY  WRITE 10 fc:00:1 0 EOF\n1: -> FLOCK  ADVISORY  WRITE 20 fc:00:1 0 EOF\n\
                     2: POSIX  ADVISORY  READ 30 fc:00:2 0 EOF\n";
        assert!(waits_for(locks, &[10]));
        assert!(!waits_for(locks, &[20]));
        assert!(!waits_for(locks, &[30]));
        // Both are ours: that is no reason.
        assert!(!waits_for(locks, &[10, 20]));
    }

    #[test]
    fn builds_get_other_processors() {
        let all: Vec<usize> = (0..8).collect();
        let low = vec![0, 1, 2, 3];
        let high = vec![4, 5, 6, 7];
        assert_eq!(least_used(&all, 4, &[]), low);
        assert_eq!(least_used(&all, 4, std::slice::from_ref(&low)), high);
        assert_eq!(least_used(&all, 4, std::slice::from_ref(&high)), low);
        // Full: a third one shares, and with the smaller crowd.
        assert_eq!(least_used(&all, 4, &[low.clone(), high.clone()]), low);
        assert_eq!(least_used(&all, 4, &[low.clone(), high, low]), [4, 5, 6, 7]);
        // One that may use everything does not count against a place.
        assert_eq!(least_used(&all, 2, &[all.clone(), vec![0, 1]]), [2, 3]);
        assert_eq!(least_used(&[2, 5, 7], 1, &[vec![2]]), [5]);
        assert!(least_used(&[], 3, &[]).is_empty());
    }
}
