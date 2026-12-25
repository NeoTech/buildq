//! Thin wrappers around the few Linux calls that the standard library lacks.
//! All `unsafe` code of the program is in this file.

use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

fn check(r: libc::c_int) -> io::Result<libc::c_int> {
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r)
    }
}

fn c_path(p: &Path) -> io::Result<CString> {
    CString::new(p.as_os_str().as_bytes()).map_err(io::Error::other)
}

/// Processors of the machine that are switched on.
pub fn processors() -> usize {
    usize::try_from(unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) }).unwrap_or(1).max(1)
}

pub fn uid() -> u32 {
    unsafe { libc::getuid() }
}

/// Milliseconds since boot, sleep included.
pub fn now_ms() -> u64 {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut t) };
    (t.tv_sec as u64) * 1000 + (t.tv_nsec as u64) / 1_000_000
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
/// file frees it.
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
    let mut l = flock(libc::F_WRLCK as _, at);
    check(unsafe { libc::fcntl(f.as_raw_fd(), libc::F_OFD_GETLK, &mut l) }).is_ok()
        && l.l_type != libc::F_UNLCK as libc::c_short
}

// ---- files -----------------------------------------------------------------

pub fn mkfifo(p: &Path) -> io::Result<()> {
    let c = c_path(p)?;
    check(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }).map(drop)
}

/// Unread bytes in a pipe.
pub fn unread(f: &File) -> usize {
    let mut n: libc::c_int = 0;
    match check(unsafe { libc::ioctl(f.as_raw_fd(), libc::FIONREAD, &mut n) }) {
        Ok(_) => usize::try_from(n).unwrap_or(0),
        Err(_) => 0,
    }
}

/// A pipe whose ends are both closed on exec: (read, write).
pub fn pipe() -> io::Result<(File, File)> {
    let mut fds = [0; 2];
    check(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) })?;
    let [r, w] = fds;
    Ok(unsafe { (File::from_raw_fd(r), File::from_raw_fd(w)) })
}

pub fn memfd() -> io::Result<File> {
    let fd = check(unsafe { libc::memfd_create(c"buildq".as_ptr(), libc::MFD_CLOEXEC) })?;
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Take over a descriptor that the parent process left open for us, and close
/// it on exec. None when the number is not an open descriptor.
pub fn adopt_fd(fd: RawFd) -> Option<File> {
    if fd < 3 {
        return None;
    }
    check(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) }).ok()?;
    Some(unsafe { File::from_raw_fd(fd) })
}

pub fn restore_stderr(f: &File) {
    unsafe { libc::dup2(f.as_raw_fd(), 2) };
}

pub fn dup_stderr() -> io::Result<OwnedFd> {
    let fd = check(unsafe { libc::fcntl(2, libc::F_DUPFD_CLOEXEC, 3) })?;
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub struct Inotify(OwnedFd);

impl Inotify {
    pub fn new() -> io::Result<Inotify> {
        let fd = check(unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) })?;
        Ok(Inotify(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    /// Tell us when the file is written, or closed by a writer (also when the
    /// kernel closes it for a process that was killed). With `reads` also when
    /// it is read; never ask that for a file that we read ourselves in return.
    pub fn watch(&self, p: &Path, reads: bool) -> io::Result<i32> {
        let c = c_path(p)?;
        let mask = libc::IN_MODIFY | if reads { libc::IN_ACCESS } else { libc::IN_CLOSE_WRITE };
        check(unsafe { libc::inotify_add_watch(self.0.as_raw_fd(), c.as_ptr(), mask) })
    }

    /// Empty the event queue; true if one of the events was for `watch`.
    pub fn drain(&self, watch: i32) -> bool {
        let mut hit = false;
        let mut buf = [0u8; 4096];
        loop {
            let n = unsafe { libc::read(self.0.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            let Some(mut rest) = usize::try_from(n).ok().and_then(|n| buf.get(..n)) else {
                return hit;
            };
            if rest.is_empty() {
                return hit;
            }
            // struct inotify_event: wd, mask, cookie, len, name[len]
            while let (Some(wd), Some(len)) = (rest.first_chunk::<4>(), rest.get(12..16)) {
                hit |= i32::from_ne_bytes(*wd) == watch;
                let len = <[u8; 4]>::try_from(len).map_or(0, u32::from_ne_bytes) as usize;
                rest = rest.get(16 + len..).unwrap_or(&[]);
            }
        }
    }
}

impl AsRawFd for Inotify {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

/// Wait until one of the descriptors has something. Returns one flag for each.
pub fn poll<const N: usize>(fds: [RawFd; N], timeout_ms: u64) -> [bool; N] {
    let mut p = fds.map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
    let t = libc::c_int::try_from(timeout_ms).unwrap_or(libc::c_int::MAX);
    let n = unsafe { libc::poll(p.as_mut_ptr(), N as libc::nfds_t, t) };
    p.map(|p| n > 0 && p.revents != 0)
}

/// Wait until the other side of a terminal is gone.
#[cfg(feature = "tui")]
pub fn wait_for_hangup(fd: RawFd) {
    // No events: the kernel reports a hangup in any case.
    let mut p = libc::pollfd { fd, events: 0, revents: 0 };
    while unsafe { libc::poll(&mut p, 1, -1) } < 1 {
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return;
        }
    }
}

// ---- signals ---------------------------------------------------------------

/// Signals that are passed on to the build.
pub const FORWARD: [i32; 6] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT, libc::SIGUSR1, libc::SIGUSR2];

/// Signals of FORWARD that ask the build to stop.
pub fn asks_to_stop(sig: i32) -> bool {
    matches!(sig, libc::SIGINT | libc::SIGTERM | libc::SIGHUP | libc::SIGQUIT)
}

fn mask_change(how: libc::c_int, sigs: &[i32]) -> u64 {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        let mut old: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for s in sigs {
            libc::sigaddset(&mut set, *s);
        }
        libc::sigprocmask(how, &set, &mut old);
        (1..64).fold(0, |bits, s| bits | (u64::from(libc::sigismember(&old, s) == 1) << s))
    }
}

pub struct Signal {
    pub number: i32,
    /// Sent by a process with kill(); false for Ctrl-C and the like, which the
    /// terminal sends to the whole foreground group by itself.
    pub from_process: bool,
}

pub struct Signals {
    fd: OwnedFd,
    /// The signal mask from before, one bit for each signal.
    pub old_mask: u64,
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
            (n == size as isize).then_some(Signal { number: i.ssi_signo as i32, from_process: i.ssi_code <= 0 })
        }
    }
}

impl AsRawFd for Signals {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

/// Set the signal mask to exactly these bits.
pub fn set_mask(bits: u64) {
    let sigs: Vec<i32> = (1..64).filter(|s| bits >> s & 1 == 1).collect();
    mask_change(libc::SIG_SETMASK, &sigs);
}

/// Hold back Ctrl-Z, so that we are never stopped while others wait for a lock.
pub fn hold_ctrl_z(on: bool) {
    mask_change(if on { libc::SIG_BLOCK } else { libc::SIG_UNBLOCK }, &[libc::SIGTSTP]);
}

pub fn kill(pid: i32, sig: i32) {
    if pid > 0 {
        unsafe { libc::kill(pid, sig) };
    }
}

// ---- processes -------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Exit {
    Code(i32),
    Signal(i32),
}

impl Exit {
    pub fn code(self) -> i32 {
        match self {
            Exit::Code(c) => c,
            Exit::Signal(s) => 128 + s,
        }
    }
}

/// Collect one ended child, if there is one: `Ok(None)` when none has ended yet,
/// an error when there are no children at all.
pub fn reap() -> io::Result<Option<(i32, Exit)>> {
    let mut st = 0;
    let pid = check(unsafe { libc::waitpid(-1, &mut st, libc::WNOHANG) })?;
    let exit = if libc::WIFSIGNALED(st) { Exit::Signal(libc::WTERMSIG(st)) } else { Exit::Code(libc::WEXITSTATUS(st)) };
    Ok((pid > 0).then_some((pid, exit)))
}

/// End this process the way the build ended, so that our caller sees the same.
pub fn end_like(e: Exit) -> ! {
    unsafe {
        if let Exit::Signal(s) = e {
            let none = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            libc::setrlimit(libc::RLIMIT_CORE, &none);
            libc::signal(s, libc::SIG_DFL);
            libc::raise(s);
            set_mask(0);
        }
        libc::_exit(e.code())
    }
}

/// Split this process in two. True in the child. Only call it while the
/// process has one thread.
pub fn fork() -> io::Result<Option<i32>> {
    let pid = check(unsafe { libc::fork() })?;
    Ok((pid != 0).then_some(pid))
}

/// Children whose parent dies come to us, not to init.
pub fn become_subreaper() {
    unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) };
}

/// Bytes that a normal user can still write on the disk of `p`.
#[cfg(feature = "tui")]
pub fn disk_free(p: &Path) -> Option<u64> {
    let c = c_path(p).ok()?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    check(unsafe { libc::statvfs(c.as_ptr(), &mut s) }).ok()?;
    #[allow(clippy::unnecessary_cast)]
    (s.f_bavail as u64).checked_mul(s.f_frsize as u64)
}

/// Start in a group of its own, with a clean signal mask. It gets SIGKILL when
/// the thread that started it ends.
#[cfg(feature = "tui")]
pub fn prepare_helper(cmd: &mut Command) {
    cmd.process_group(0);
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0);
            set_mask(0);
            Ok(())
        });
    }
}

#[cfg(feature = "tui")]
pub fn kill_group(leader: u32) {
    if let Some(pid) = i32::try_from(leader).ok().filter(|p| *p > 1) {
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
}

/// Before exec in the new process: ask the kernel to kill it when we die, and
/// leave the listed descriptors open.
pub fn prepare_child(cmd: &mut Command, keep: Vec<RawFd>) {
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

/// Some facts of a process.
pub struct Stat {
    pub pid: i32,
    pub name: String,
    pub state: char,
    pub ppid: i32,
    pub session: i32,
}

pub fn stat(pid: i32) -> Option<Stat> {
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

pub fn processes() -> Vec<Stat> {
    std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| stat(e.file_name().to_str()?.parse().ok()?))
        .filter(|s| s.state != 'Z')
        .collect()
}

/// All living processes below `root`.
pub fn descendants(root: i32) -> Vec<Stat> {
    let mut left = processes();
    let mut found: Vec<Stat> = Vec::new();
    loop {
        let (new, rest): (Vec<_>, Vec<_>) =
            left.into_iter().partition(|s| s.ppid == root || found.iter().any(|f| f.pid == s.ppid));
        if new.is_empty() {
            return found;
        }
        found.extend(new);
        left = rest;
    }
}
