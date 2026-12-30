//! What Linux and macOS have in common: files with locks, the job server in a
//! named pipe, the two processes of a build, and their end.

use std::ffi::{CString, OsString};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::os::{self, Family, Fork, Signals};
use super::{code_for, Bounds, Exit, Freezer, How, Started};
use crate::run::FAILED;
use crate::say;

pub(super) fn check(r: libc::c_int) -> io::Result<libc::c_int> {
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r)
    }
}

pub(super) fn c_path(p: &Path) -> io::Result<CString> {
    CString::new(p.as_os_str().as_bytes()).map_err(io::Error::other)
}

// ---- the machine -----------------------------------------------------------

/// Processors of the machine that are switched on.
pub fn processors() -> usize {
    usize::try_from(unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) }).unwrap_or(1).max(1)
}

/// Milliseconds since boot, sleep included. The same for all processes.
pub fn now_ms() -> u64 {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(os::BOOT_CLOCK, &mut t) };
    (t.tv_sec as u64) * 1000 + (t.tv_nsec as u64) / 1_000_000
}

/// Bytes that a normal user can still write on the disk of `p`.
#[cfg(any(feature = "tui", feature = "cluster"))]
pub fn disk_free(p: &Path) -> Option<u64> {
    let c = c_path(p).ok()?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    check(unsafe { libc::statvfs(c.as_ptr(), &mut s) }).ok()?;
    #[allow(clippy::unnecessary_cast)]
    (s.f_bavail as u64).checked_mul(s.f_frsize as u64)
}

// ---- where the files are -----------------------------------------------------

type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

fn folder(env: Env, name: &str) -> Option<PathBuf> {
    env(name).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// The home folder of the user.
pub fn home(env: Env) -> Option<PathBuf> {
    folder(env, "HOME")
}

/// The folder in which programs keep their settings.
pub fn config_home(env: Env) -> Option<PathBuf> {
    folder(env, "XDG_CONFIG_HOME").or_else(|| home(env).map(|h| h.join(".config")))
}

/// The folder in which programs keep their logs.
pub fn log_home(env: Env, home: Option<&Path>) -> Option<PathBuf> {
    folder(env, "XDG_STATE_HOME").or_else(|| home.map(|h| h.join(".local/state")))
}

/// The folder in which programs keep what they can make again.
pub fn cache_home(env: Env, home: Option<&Path>) -> Option<PathBuf> {
    folder(env, "XDG_CACHE_HOME").or_else(|| home.map(|h| h.join(".cache")))
}

/// The folder of the shared state, if no setting names one. All builds of the
/// user must find the same one, so this does not look at the environment: a
/// build started without XDG_RUNTIME_DIR (cron, ssh) belongs to the others.
pub fn state_folder(home: Option<&Path>) -> Option<PathBuf> {
    os::run_folder().map(|r| r.join("buildq")).or_else(|| home.map(|h| h.join(".cache/buildq")))
}

// ---- files -------------------------------------------------------------------

/// Make a folder that only this user can use.
pub fn private_folder(p: &Path) -> io::Result<()> {
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(p)
}

/// A file with locks on single bytes.
pub type LockFile = File;

/// The path of the job server is in CARGO_MAKEFLAGS, which is split at spaces.
pub const STATE_PATH_TRAVELS: bool = true;

/// For systems where a file that is being replaced cannot be opened. Not here.
pub fn patient<T>(mut f: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    f()
}

/// The file itself, behind all links.
pub fn real_path(p: &Path) -> io::Result<PathBuf> {
    std::fs::canonicalize(p)
}

/// Open it only to look.
pub fn open_to_look(p: &Path) -> io::Result<File> {
    File::open(p)
}

/// Open a file to read and write it, and make it if there is none.
pub fn open_shared(p: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600).open(p)
}

/// A new, empty file in the place of an old one.
pub fn create_private(p: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(p)
}

/// Every write goes to the end of the file, in one piece.
pub fn open_log(p: &Path) -> io::Result<File> {
    OpenOptions::new().append(true).create(true).mode(0o600).open(p)
}

pub fn read_at(f: &File, b: &mut [u8], at: u64) -> io::Result<usize> {
    f.read_at(b, at)
}

pub fn write_all_at(f: &File, b: &[u8], at: u64) -> io::Result<()> {
    f.write_all_at(b, at)
}

/// Changes when somebody writes or replaces the file. Follows a link, so a new
/// target counts too.
pub type Stamp = (i64, i64, u64, u64);

pub fn stamp(p: &Path) -> Option<Stamp> {
    let m = std::fs::metadata(p).ok()?;
    Some((m.mtime(), m.mtime_nsec(), m.len(), m.ino()))
}

/// Who may read and write a file.
#[derive(Clone, Copy)]
pub struct Access(u32);

/// The rights of this file. Only for this user if it does not exist.
pub fn access(p: &Path) -> Access {
    Access(std::fs::metadata(p).map_or(0o600, |m| m.permissions().mode() & 0o777))
}

/// Put this text into the file `new`, which must not exist, and then give it the
/// name `path`. Others see the old file or the new one, never a part of it.
pub fn replace(new: &Path, path: &Path, text: &str, access: Access) -> io::Result<()> {
    let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(new)?;
    f.write_all(text.as_bytes())?;
    f.set_permissions(std::fs::Permissions::from_mode(access.0))?;
    f.sync_all()?;
    std::fs::rename(new, path)?;
    // The rename itself reaches the disk with the folder.
    path.parent().map_or(Ok(()), |p| File::open(p).and_then(|d| d.sync_all()).or(Ok(())))
}

// ---- locks -----------------------------------------------------------------

/// Does somebody else hold a lock on one of these bytes?
pub fn any_locked(f: &File, from: i64, to: i64) -> bool {
    let mut l = flock(libc::F_WRLCK as _, from);
    l.l_len = (to - from).max(1) as _;
    check(unsafe { libc::fcntl(f.as_raw_fd(), libc::F_OFD_GETLK, &mut l) }).is_ok()
        && l.l_type != libc::F_UNLCK as libc::c_short
}

/// Wait until we are the only one that has this folder locked. Dropping the
/// result frees it.
pub fn lock_folder(p: &Path) -> io::Result<File> {
    let f = File::open(p)?;
    check(unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) })?;
    Ok(f)
}

fn flock(kind: libc::c_int, at: i64) -> libc::flock {
    let mut l: libc::flock = unsafe { std::mem::zeroed() };
    l.l_type = kind as _;
    l.l_whence = libc::SEEK_SET as _;
    l.l_start = at as _;
    l.l_len = 1;
    l
}

/// Take the lock on one byte. The lock belongs to the open file, so the kernel
/// drops it when the last process that has the file open is gone.
pub fn try_lock(f: &File, at: i64) -> io::Result<bool> {
    let l = flock(libc::F_WRLCK as _, at);
    match check(unsafe { libc::fcntl(f.as_raw_fd(), libc::F_OFD_SETLK, &l) }) {
        Ok(_) => Ok(true),
        Err(e) if matches!(e.raw_os_error(), Some(libc::EAGAIN | libc::EACCES)) => Ok(false),
        Err(e) => Err(e),
    }
}

pub fn unlock(f: &File, at: i64) -> io::Result<()> {
    let l = flock(libc::F_UNLCK as _, at);
    check(unsafe { libc::fcntl(f.as_raw_fd(), libc::F_OFD_SETLK, &l) }).map(drop)
}

/// Does somebody else hold the lock? Asks only; takes nothing.
pub fn is_locked(f: &File, at: i64) -> bool {
    any_locked(f, at, at + 1)
}

/// Hold back Ctrl-Z, so that we are never stopped while others wait for a lock.
pub fn hold_ctrl_z(on: bool) {
    mask_change(if on { libc::SIG_BLOCK } else { libc::SIG_UNBLOCK }, &[libc::SIGTSTP]);
}

// ---- waiting -----------------------------------------------------------------

/// Something that can end a `wait`.
#[derive(Clone, Copy)]
pub struct Wake(pub(super) RawFd);

impl Wake {
    /// Never wakes. (-1 is allowed in poll.)
    pub const NEVER: Wake = Wake(-1);
}

/// Wait until one of the descriptors has something. Returns one flag for each.
pub(super) fn poll<const N: usize>(fds: [RawFd; N], timeout_ms: u64) -> [bool; N] {
    let mut p = fds.map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
    let t = libc::c_int::try_from(timeout_ms).unwrap_or(libc::c_int::MAX);
    let n = unsafe { libc::poll(p.as_mut_ptr(), N as libc::nfds_t, t) };
    p.map(|p| n > 0 && p.revents != 0)
}

/// Unread bytes in a pipe.
fn unread(f: &File) -> usize {
    let mut n: libc::c_int = 0;
    match check(unsafe { libc::ioctl(f.as_raw_fd(), libc::FIONREAD, &mut n) }) {
        Ok(_) => usize::try_from(n).unwrap_or(0),
        Err(_) => 0,
    }
}

/// A pipe whose ends are both closed on exec: (read, write).
pub(super) fn pipe() -> io::Result<(File, File)> {
    let [r, w] = os::raw_pipe()?;
    Ok(unsafe { (File::from_raw_fd(r), File::from_raw_fd(w)) })
}

// ---- the job server ------------------------------------------------------------

/// The job server of one build: a named pipe. cargo and make read a byte from
/// it before a step and write it back after.
pub struct JobServer {
    pipe: File,
    /// Only to count the unread bytes: macOS answers for the wrong end when a
    /// descriptor can also write.
    look: File,
    path: PathBuf,
    catcher: Option<Catcher>,
}

fn pipe_path(dir: &Path, slot: usize) -> PathBuf {
    dir.join(format!("fifo-{slot}"))
}

impl JobServer {
    pub fn new(dir: &Path, slot: usize) -> io::Result<JobServer> {
        let path = pipe_path(dir, slot);
        let _ = std::fs::remove_file(&path);
        let c = c_path(&path)?;
        check(unsafe { libc::mkfifo(c.as_ptr(), 0o600) })?;
        let pipe = OpenOptions::new().read(true).write(true).custom_flags(libc::O_NONBLOCK).open(&path)?;
        let look = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&path)?;
        Ok(JobServer { pipe, look, path, catcher: None })
    }

    /// For the watch on Linux.
    #[allow(dead_code)]
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// For the watch on macOS.
    #[allow(dead_code)]
    pub(super) fn fd(&self) -> RawFd {
        self.pipe.as_raw_fd()
    }

    /// The value of `--jobserver-auth`.
    pub fn auth(&self) -> String {
        format!("fifo:{}", self.path.display())
    }

    /// Threads that are offered but not taken.
    pub fn unread(&self) -> usize {
        unread(&self.look)
    }

    /// Offer one more thread.
    pub fn put(&self) -> bool {
        matches!((&self.pipe).write(b"+"), Ok(1))
    }

    /// Take an offer back. False when the build was faster.
    pub fn take(&self) -> bool {
        matches!((&self.pipe).read(&mut [0]), Ok(1))
    }

    /// Get in line for this many threads that the build gives back.
    pub fn catch(&mut self, threads: usize) {
        if self.catcher.is_none() {
            self.catcher = Catcher::new(&self.path).ok();
        }
        if let Some(c) = &mut self.catcher {
            c.ask(threads);
        }
    }

    /// How many threads came in since the last call.
    pub fn caught(&mut self) -> usize {
        self.catcher.as_mut().map_or(0, Catcher::collect)
    }

    /// Wakes when `caught` has something.
    pub fn wake(&self) -> Wake {
        self.catcher.as_ref().map_or(Wake::NEVER, |c| Wake(c.caught.as_raw_fd()))
    }
}

/// Offered but not taken threads of another build.
pub fn offered(dir: &Path, slot: usize) -> usize {
    let pipe = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(pipe_path(dir, slot));
    pipe.map_or(0, |f| unread(&f))
}

pub fn remove_job_server(dir: &Path, slot: usize) {
    let _ = std::fs::remove_file(pipe_path(dir, slot));
}

/// Threads that each read one byte from the pipe when asked.
///
/// A busy build has readers that sleep on the pipe, and the kernel hands a byte
/// that comes back to the sleeper that came first. We would never see it. So we
/// must be in that line too, and more than once: after each byte the build gets
/// in line again.
struct Catcher {
    ask: File,
    caught: File,
    asked: usize,
}

const CATCHERS: usize = 4;

impl Catcher {
    fn new(path: &Path) -> io::Result<Catcher> {
        let jobs = Arc::new(OpenOptions::new().read(true).write(true).open(path)?);
        let (wanted, ask) = pipe()?;
        let (caught, tell) = pipe()?;
        let (wanted, tell) = (Arc::new(wanted), Arc::new(tell));
        for _ in 0..CATCHERS {
            let (jobs, wanted, tell) = (jobs.clone(), wanted.clone(), tell.clone());
            std::thread::Builder::new().name("catcher".into()).stack_size(64 << 10).spawn(move || {
                let mut b = [0u8; 1];
                while (&*wanted).read_exact(&mut b).is_ok()
                    && (&*jobs).read_exact(&mut b).is_ok()
                    && (&*tell).write_all(&b).is_ok()
                {}
            })?;
        }
        Ok(Catcher { ask, caught, asked: 0 })
    }

    fn ask(&mut self, bytes: usize) {
        while self.asked < bytes.min(CATCHERS) && self.ask.write_all(b"?").is_ok() {
            self.asked += 1;
        }
    }

    /// How many bytes the threads have caught.
    fn collect(&mut self) -> usize {
        let n = unread(&self.caught).min(self.asked);
        let read = (0..n).take_while(|_| self.caught.read_exact(&mut [0]).is_ok()).count();
        self.asked -= read;
        read
    }
}

// ---- signals ---------------------------------------------------------------

/// Signals that are passed on to the build.
pub(super) const FORWARD: [i32; 6] =
    [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT, libc::SIGUSR1, libc::SIGUSR2];

/// Who sent a signal.
#[derive(Clone, Copy, PartialEq)]
#[allow(dead_code)] // Linux always knows; macOS never says that it was the terminal.
pub(super) enum Sender {
    /// Somebody with kill(). It reached one process, so pass it on.
    Process,
    /// Ctrl-C and the like. The terminal gives it to the command by itself.
    Terminal,
    /// One of the two. See `Both`.
    Unknown,
}

/// Signals of FORWARD that ask the build to stop.
fn asks_to_stop(sig: i32) -> bool {
    matches!(sig, libc::SIGINT | libc::SIGTERM | libc::SIGHUP | libc::SIGQUIT)
}

/// For this thread only: sigprocmask on macOS changes the mask of all threads.
/// Returns the mask from before, one bit for each signal.
pub(super) fn mask_change(how: libc::c_int, sigs: &[i32]) -> u64 {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        let mut old: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for s in sigs {
            libc::sigaddset(&mut set, *s);
        }
        libc::pthread_sigmask(how, &set, &mut old);
        (1..SIGNALS).fold(0, |bits, s| bits | (u64::from(libc::sigismember(&old, s) == 1) << s))
    }
}

pub(super) const SIGNALS: i32 = os::SIGNALS;

pub(super) fn kill(pid: i32, sig: i32) {
    if pid > 0 {
        unsafe { libc::kill(pid, sig) };
    }
}

/// Somebody asks this program to end.
#[cfg(feature = "tui")]
pub struct Stops(Signals);

#[cfg(feature = "tui")]
impl Stops {
    pub fn take() -> io::Result<Stops> {
        Signals::take().map(Stops)
    }

    /// How to end, if somebody asked for it.
    pub fn asked(&self) -> Option<Exit> {
        std::iter::from_fn(|| self.0.next()).find(|s| asks_to_stop(s.number)).map(|s| Exit(How::Signal(s.number)))
    }
}

/// End this program when the terminal of its input is gone.
#[cfg(feature = "tui")]
pub fn end_with_terminal() -> io::Result<()> {
    let gone = || {
        os::wait_for_hangup(io::stdin().as_raw_fd());
        std::process::exit(128 + libc::SIGHUP);
    };
    std::thread::Builder::new().name("hangup".into()).spawn(gone).map(drop)
}

// ---- for the cluster ---------------------------------------------------------

/// Characters that a file name from another machine must not have here.
#[cfg(feature = "cluster")]
pub const ODD_IN_NAMES: &[char] = &[];

/// The name of this machine in its network.
#[cfg(feature = "cluster")]
pub fn host_name() -> Option<String> {
    let mut name = [0u8; 256];
    check(unsafe { libc::gethostname(name.as_mut_ptr().cast(), name.len() - 1) }).ok()?;
    let end = name.iter().position(|b| *b == 0)?;
    String::from_utf8(name.get(..end)?.to_vec()).ok().filter(|n| !n.is_empty())
}

/// Can only the owner read this file? A secret that others can read is none.
#[cfg(feature = "cluster")]
pub fn only_owner_reads(p: &Path) -> io::Result<bool> {
    let m = std::fs::metadata(p)?;
    Ok(m.mode() & 0o077 == 0 && m.uid() == unsafe { libc::getuid() })
}

#[cfg(feature = "cluster")]
pub fn is_executable(m: &std::fs::Metadata) -> bool {
    m.mode() & 0o111 != 0
}

/// A file from another machine is for its owner here, whatever it was there.
#[cfg(feature = "cluster")]
pub fn set_executable(p: &Path, on: bool) -> io::Result<()> {
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(if on { 0o755 } else { 0o644 }))
}

#[cfg(feature = "cluster")]
pub fn make_link(to: &Path, at: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(to, at)
}

/// A UDP socket on this port that other programs of this machine can share, so
/// that each of them hears a broadcast.
#[cfg(feature = "cluster")]
pub fn udp_shared(port: u16) -> io::Result<std::net::UdpSocket> {
    let fd = check(unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) })?;
    // From here on the socket closes itself, also on an error.
    let socket = unsafe { std::net::UdpSocket::from_raw_fd(fd) };
    check(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) })?;
    let on: libc::c_int = 1;
    let size = |n: usize| n as libc::socklen_t;
    for option in os::SHARE_A_PORT {
        let value = (&raw const on).cast();
        check(unsafe { libc::setsockopt(fd, libc::SOL_SOCKET, *option, value, size(size_of::<libc::c_int>())) })?;
    }
    let mut any: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    any.sin_family = libc::AF_INET as _;
    any.sin_port = port.to_be();
    check(unsafe { libc::bind(fd, (&raw const any).cast(), size(size_of::<libc::sockaddr_in>())) })?;
    Ok(socket)
}

/// Give a signal to a process. False: this system cannot, so end the process.
#[cfg(feature = "cluster")]
pub fn pass_signal(pid: u32, number: i32) -> bool {
    match i32::try_from(pid) {
        Ok(pid) if (1..os::SIGNALS).contains(&number) => {
            kill(pid, number);
            true
        }
        _ => false,
    }
}

/// How a process ended, as a shell shows it.
#[cfg(feature = "cluster")]
pub fn code_of(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status.code().or_else(|| status.signal().map(|s| 128 + s)).unwrap_or(FAILED)
}

// ---- processes -------------------------------------------------------------

/// Collect one ended child, if there is one: `Ok(None)` when none has ended yet,
/// an error when there are no children at all.
pub(super) fn reap() -> io::Result<Option<(i32, Exit)>> {
    let mut st = 0;
    let pid = check(unsafe { libc::waitpid(-1, &mut st, libc::WNOHANG) })?;
    let how = if libc::WIFSIGNALED(st) { How::Signal(libc::WTERMSIG(st)) } else { How::Code(libc::WEXITSTATUS(st)) };
    Ok((pid > 0).then_some((pid, Exit(how))))
}

/// End this process the way the build ended, so that our caller sees the same.
pub fn end_like(e: Exit) -> ! {
    unsafe {
        if let How::Signal(s) = e.0 {
            let none = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            libc::setrlimit(libc::RLIMIT_CORE, &none);
            libc::signal(s, libc::SIG_DFL);
            libc::raise(s);
            mask_change(libc::SIG_SETMASK, &[]);
        }
        libc::_exit(e.code())
    }
}

/// How buildq ends when the command could not start.
pub fn not_started(e: &io::Error) -> Exit {
    Exit::with(code_for(e))
}

/// Run a command in the place of this process. Comes back when it could not
/// start, or, where no process can become another one, when it has ended.
pub fn become_command(command: &[OsString]) -> io::Result<Exit> {
    match command.split_first() {
        Some((program, args)) => Err(Command::new(program).args(args).exec()),
        None => Err(io::ErrorKind::NotFound.into()),
    }
}

/// Run a line for the shell and read what it writes, but not longer than the
/// limit. Its whole process group ends with it. True: it did not end in time.
#[cfg(feature = "tui")]
pub fn capture(
    line: &str,
    limit: Duration,
    stop: &std::sync::atomic::AtomicBool,
    most: usize,
) -> io::Result<(Vec<u8>, bool)> {
    use std::process::Stdio;
    let mut c = Command::new("sh");
    c.args(["-c", line]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    c.process_group(0);
    unsafe {
        c.pre_exec(|| {
            os::prepare_helper();
            Ok(())
        });
    }
    let mut child = c.spawn()?;
    let begin = Instant::now();
    let mut bytes = Vec::new();
    let mut late = true;
    if let Some(mut out) = child.stdout.take() {
        let mut buf = [0u8; 4096];
        while begin.elapsed() < limit && !stop.load(std::sync::atomic::Ordering::Relaxed) {
            let [ready] = poll([out.as_raw_fd()], 100);
            if !ready {
                continue;
            }
            match out.read(&mut buf) {
                Ok(n) if n > 0 && bytes.len() < most => bytes.extend(buf.iter().take(n)),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                _ => {
                    late = false;
                    break;
                }
            }
        }
    }
    if let Some(pid) = i32::try_from(child.id()).ok().filter(|p| *p > 1) {
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
    let _ = child.wait();
    Ok((bytes, late))
}

// ---- the two processes of a build ----------------------------------------------

/// Leftover processes get this long to react to SIGTERM.
const GRACE: Duration = Duration::from_secs(2);

/// Run `build` in a second process, the *keeper*. This one, the *front*, stays:
/// it passes signals on and ends the way the build ended. If one of the two is
/// killed, the other one cleans up: no compiler runs on without its locks.
pub fn guarded(build: impl FnOnce(&mut Guard) -> Result<Exit, String>) -> Result<Exit, String> {
    let signals = Signals::take().map_err(|e| format!("signals: {e}"))?;
    let (life, hold) = UnixStream::pair().map_err(|e| format!("socket: {e}"))?;
    let family = Family::new();
    let keeper = match signals.fork() {
        Ok(Fork::Parent(pid)) => pid,
        Ok(Fork::Child(own)) => {
            drop(hold);
            let mut guard = Guard {
                signals: own,
                front: life,
                front_gone: false,
                family: Family::new(),
                command: 0,
                bounds: None,
                told_to_stop: false,
                last: None,
                both: Both::default(),
            };
            let exit = build(&mut guard).unwrap_or_else(|e| {
                say(&e);
                Exit::with(FAILED)
            });
            end_like(exit)
        }
        Err(e) => return Err(format!("fork: {e}")),
    };
    family.add(keeper);
    drop(life);
    let mut keeper_talks = true;
    loop {
        let [_, asks] = poll([signals.wake().0, if keeper_talks { hold.as_raw_fd() } else { -1 }], 60_000);
        let asks = asks && {
            keeper_talks = matches!((&hold).read(&mut [0; 16]), Ok(n) if n > 0);
            keeper_talks
        };
        while let Some(s) = signals.next() {
            match s.from {
                _ if s.number == libc::SIGCHLD => {}
                Sender::Process => kill(keeper, s.number),
                Sender::Terminal => {}
                Sender::Unknown => drop((&hold).write(&[s.number as u8])),
            }
        }
        if asks {
            // Only now: all our signals are on their way before the answer.
            let _ = (&hold).write(&[ASK]);
        }
        loop {
            match reap() {
                Ok(Some((pid, exit))) if pid == keeper => {
                    if let How::Signal(_) = exit.0 {
                        stop_leftovers(&family, None);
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

/// What the keeper has of the outside: the wishes of the user, the life of the
/// front, and the command.
pub struct Guard {
    signals: Signals,
    /// Says which signals of an unknown sender the front got, and closes when the
    /// front is gone.
    front: UnixStream,
    front_gone: bool,
    family: Family,
    command: i32,
    bounds: Option<Bounds>,
    told_to_stop: bool,
    last: Option<(i32, Instant)>,
    both: Both,
}

/// Finds out if a signal of an unknown sender was from the terminal.
///
/// The terminal sends it to the whole group: to the front, to us and to the
/// command. kill() reaches only one of the two, and then we must pass it on. The
/// front tells us what it got. If it says nothing, we ask: it then looks at its
/// signals first and answers after that. So it does not matter how slow it is.
#[derive(Default)]
struct Both(Vec<Lone>);

struct Lone {
    number: i32,
    reached: Reached,
    at: Instant,
    /// We asked the front about it.
    asked: bool,
    /// The front answered, and did not have it.
    sure: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Reached {
    Front,
    Keeper,
}

/// The question to the front, and the answer. No signal has this number.
const ASK: u8 = 0;

impl Both {
    /// The kernel needs a moment to give a signal to all processes of a group.
    const WAIT: Duration = Duration::from_millis(200);

    fn add(&mut self, number: i32, reached: Reached, at: Instant) {
        // The other one got it as well: the terminal, so the command has it.
        match self.0.iter().position(|l| l.number == number && l.reached != reached) {
            Some(i) => drop(self.0.remove(i)),
            None => self.0.push(Lone { number, reached, at, asked: false, sure: false }),
        }
    }

    /// Must we ask the front now?
    fn ask(&mut self, now: Instant) -> bool {
        let old = |l: &&mut Lone| l.reached == Reached::Keeper && !l.asked && now.duration_since(l.at) >= Self::WAIT;
        self.0.iter_mut().filter(old).map(|l| l.asked = true).count() > 0
    }

    fn answered(&mut self) {
        self.0.iter_mut().for_each(|l| l.sure |= l.asked);
    }

    /// One that only one of the two got. Look at our own signals before.
    fn alone(&mut self, now: Instant) -> Option<i32> {
        let lone = |l: &Lone| l.sure || l.reached == Reached::Front && now.duration_since(l.at) >= Self::WAIT;
        let i = self.0.iter().position(lone)?;
        Some(self.0.remove(i).number)
    }
}

impl Guard {
    /// Wait until something happens, but not longer than this.
    pub fn wait(&mut self, [a, b]: [Wake; 2], ms: u64) {
        let ms = if self.both.0.is_empty() { ms } else { ms.min(50) };
        let [_, news, ..] = poll([self.signals.wake().0, self.front.as_raw_fd(), a.0, b.0], ms);
        if news && !self.front_gone {
            let mut numbers = [0u8; 16];
            match self.front.read(&mut numbers) {
                Ok(n) if n > 0 => {
                    let now = Instant::now();
                    numbers.iter().take(n).for_each(|s| match *s {
                        ASK => self.both.answered(),
                        s => self.both.add(i32::from(s), Reached::Front, now),
                    });
                }
                _ => self.front_gone = true,
            }
        }
    }

    /// To let the command stand still, if the system can do that.
    pub fn freezer(&self) -> Option<Freezer> {
        Freezer::of(self.command)
    }

    /// Did somebody ask the build to end?
    pub fn told_to_stop(&self) -> bool {
        self.told_to_stop
    }

    /// While no command runs: how to end, if we should give up.
    pub fn given_up(&mut self) -> Option<Exit> {
        self.wait([Wake::NEVER; 2], 0);
        if self.front_gone {
            return Some(Exit(How::Signal(libc::SIGKILL)));
        }
        if let Some(l) = self.both.0.first() {
            return Some(Exit(How::Signal(l.number)));
        }
        let signals = std::iter::from_fn(|| self.signals.next());
        { signals }.find(|s| s.number != libc::SIGCHLD).map(|s| Exit(How::Signal(s.number)))
    }

    /// Start the command, inside these bounds if the system can do that.
    pub fn start(
        &mut self,
        bounds: Option<Bounds>,
        command: &[OsString],
        env: &[(&str, String)],
    ) -> Result<Started, String> {
        match os::start_command(bounds, command, env, &self.signals)? {
            Ok(pid) => {
                (self.command, self.bounds) = (pid, bounds);
                self.family.add(pid);
                Ok(Started::Running)
            }
            Err(e) => Ok(Started::Failed(e)),
        }
    }

    /// After each `wait` while the command runs: pass signals on and see if it
    /// ended. Then nothing of the build is left either.
    pub fn attend(&mut self) -> Option<Exit> {
        if self.front_gone {
            // The front was killed. Nobody wants the result any more.
            kill(self.command, libc::SIGKILL);
            stop_leftovers(&self.family, None);
            return Some(Exit(How::Signal(libc::SIGKILL)));
        }
        while let Some(s) = self.signals.next() {
            if s.number == libc::SIGCHLD {
                continue;
            }
            self.told_to_stop |= asks_to_stop(s.number);
            // `kill` to the whole group reaches us twice: directly and through
            // the front. Pass it on once.
            let again = self.last.is_some_and(|(n, t)| n == s.number && t.elapsed().as_millis() < 200);
            if s.from == Sender::Unknown {
                self.both.add(s.number, Reached::Keeper, Instant::now());
            }
            if s.from == Sender::Process && !again {
                self.last = Some((s.number, Instant::now()));
                kill(self.command, s.number);
            }
        }
        self.told_to_stop |= self.both.0.iter().any(|l| asks_to_stop(l.number));
        let now = Instant::now();
        if self.both.ask(now) {
            let _ = (&self.front).write(&[ASK]);
        }
        while let Some(number) = self.both.alone(now) {
            kill(self.command, number);
        }
        while let Ok(Some((pid, exit))) = reap() {
            if pid == self.command {
                if let (false, How::Signal(libc::SIGKILL | libc::SIGTERM)) = (self.told_to_stop, exit.0) {
                    os::explain_kill(self.bounds);
                }
                if self.told_to_stop || matches!(exit.0, How::Signal(_)) {
                    stop_leftovers(&self.family, Some(GRACE));
                }
                return Some(exit);
            }
        }
        None
    }
}

/// End what an interrupted build left behind. Processes that made their own
/// session (servers such as sccache do that) are not part of the build.
fn stop_leftovers(family: &Family, grace: Option<Duration>) {
    let begin = Instant::now();
    let mut asked = false;
    while begin.elapsed() < GRACE * 3 {
        while let Ok(Some(_)) = reap() {}
        let left = family.living();
        if left.is_empty() {
            return;
        }
        let hard = grace.is_none_or(|g| begin.elapsed() >= g);
        if hard || !asked {
            asked = true;
            for pid in left {
                kill(pid, if hard { libc::SIGKILL } else { libc::SIGTERM });
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    say("some processes of the build did not end");
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn until(what: &str, mut ok: impl FnMut() -> bool) {
        let begin = Instant::now();
        while !ok() {
            assert!(begin.elapsed() < Duration::from_secs(20), "never happened: {what}");
            std::thread::sleep(Duration::from_micros(100));
        }
    }

    /// A busy build as cargo is: one thread sleeps in read(), others do the steps
    /// and give the byte back. How many steps does it still start until one of
    /// `rivals` of our readers has the byte?
    fn lost_races(rivals: usize) -> Vec<usize> {
        let dir = std::env::temp_dir().join(format!("buildq-races-{rivals}-{}", std::process::id()));
        private_folder(&dir).unwrap();
        let lost = (0..60)
            .map(|slot| {
                let mut jobs = JobServer::new(&dir, slot).unwrap();
                let path = jobs.auth().strip_prefix("fifo:").unwrap().to_string();
                let pipe = Arc::new(OpenOptions::new().read(true).write(true).open(path).unwrap());
                let begun = Arc::new(AtomicUsize::new(0));
                let (count, reader) = (begun.clone(), pipe.clone());
                let (work, steps) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    while (&*reader).read_exact(&mut [0]).is_ok() {
                        count.fetch_add(1, Ordering::Relaxed);
                        work.send(()).unwrap();
                    }
                });
                std::thread::spawn(move || {
                    for () in steps {
                        std::thread::sleep(Duration::from_millis(2));
                        (&*pipe).write_all(b"+").unwrap();
                    }
                });
                assert!(jobs.put());
                until("the build is busy", || begun.load(Ordering::Relaxed) > 3);
                jobs.catch(rivals);
                std::thread::sleep(Duration::from_millis(1));
                let before = begun.load(Ordering::Relaxed);
                until("we get the byte", || jobs.caught() > 0);
                begun.load(Ordering::Relaxed) - before
            })
            .collect();
        std::fs::remove_dir_all(dir).unwrap();
        lost
    }

    #[test]
    fn a_signal_for_both_is_from_the_terminal() {
        let begin = Instant::now();
        let late = begin + Both::WAIT;
        let int = libc::SIGINT;
        let mut b = Both::default();
        // Both got it, in any order, and however late the other one is.
        for (one, other) in [(Reached::Front, Reached::Keeper), (Reached::Keeper, Reached::Front)] {
            b.add(int, one, begin);
            assert!(b.alone(begin).is_none() && !b.ask(begin));
            b.ask(late);
            b.add(int, other, late);
            b.answered();
            assert_eq!(b.alone(late), None);
        }
        // Only we have it: that is sure when the front has answered.
        b.add(int, Reached::Keeper, begin);
        assert!(b.ask(late) && !b.ask(late));
        assert_eq!(b.alone(late + Both::WAIT * 100), None);
        b.answered();
        assert_eq!((b.alone(late), b.alone(late)), (Some(int), None));
        // Only the front has it.
        b.add(int, Reached::Front, begin);
        assert_eq!((b.alone(begin), b.alone(late), b.alone(late)), (None, Some(int), None));
        // An answer says nothing about one that came after the question.
        b.add(int, Reached::Keeper, late);
        b.answered();
        assert_eq!(b.alone(late), None);
    }

    #[test]
    fn a_busy_build_does_not_keep_a_byte_from_us() {
        // Linux serves the readers in their order, so it is at most one step.
        // macOS wakes all of them: one step on average, and seldom up to ten.
        let lost = lost_races(CATCHERS);
        assert!(lost.iter().sum::<usize>() <= 4 * lost.len(), "{lost:?}");
    }
}
