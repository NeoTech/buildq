//! macOS: libproc, kqueue and Mach statistics (see proc_pidinfo in
//! <libproc.h>, kqueue(2), fcntl(2) and host_statistics64 in <mach/mach_host.h>).
//!
//! macOS has no pressure in percent, no signalfd, no child subreaper, no parent
//! death signal and no scopes. DESIGN.md says what stands in for each.

use std::collections::HashSet;
use std::ffi::{CStr, OsString};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use super::unix::{check, mask_change, FORWARD};
use super::{Bounds, Exit, JobServer, Process, Wake};
use crate::brake::{Level, Pressure};

// ---- the machine -----------------------------------------------------------

/// Can this system tell how much work waits for the disk?
#[cfg(feature = "tui")]
pub const MEASURES_DISK: bool = false;

/// Why a setting does nothing on this system.
pub fn no_effect(setting: &str) -> Option<&'static str> {
    match setting {
        "disk_pressure_high" | "disk_pressure_low" => Some("macOS does not measure disk pressure"),
        "memory_pressure_high" | "memory_pressure_low" | "pressure_high" | "pressure_low" => {
            Some("macOS measures memory pressure in levels, so only `off` counts")
        }
        "scope" | "cpu_weight" | "memory_high" | "memory_max" | "swap_max" => {
            Some("macOS has no limits for a group of processes")
        }
        _ => None,
    }
}

pub(super) const SIGNALS: i32 = 32;
/// This clock goes on while the machine sleeps, see clock_gettime(3).
pub(super) const BOOT_CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC_RAW;

/// Read a number from sysctl. None if it has another size.
fn sysctl<T: Copy + Default>(name: &CStr) -> Option<T> {
    let mut value = T::default();
    let mut size = size_of::<T>();
    let out = (&raw mut value).cast();
    check(unsafe { libc::sysctlbyname(name.as_ptr(), out, &mut size, std::ptr::null_mut(), 0) }).ok()?;
    (size == size_of::<T>()).then_some(value)
}

pub fn total_memory() -> Option<u64> {
    sysctl::<u64>(c"hw.memsize")
}

/// Memory that a program can get without swapping or compressing: the free
/// pages, the pages that only hold a copy of a file, and those that their owner
/// marked as not needed.
pub fn available_memory() -> Option<u64> {
    static HOST: OnceLock<libc::mach_port_t> = OnceLock::new();
    // Each call of mach_host_self takes one more reference, so ask once.
    #[allow(deprecated)]
    let host = *HOST.get_or_init(|| unsafe { libc::mach_host_self() });
    let mut s: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
    let mut count = libc::HOST_VM_INFO64_COUNT;
    let out = (&raw mut s).cast();
    let result = unsafe { libc::host_statistics64(host, libc::HOST_VM_INFO64, out, &mut count) };
    let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
    // Speculative pages hold files too, and are also counted as free.
    let pages = (u64::from(s.free_count) + u64::from(s.external_page_count) + u64::from(s.purgeable_count))
        .saturating_sub(u64::from(s.speculative_count));
    (result == libc::KERN_SUCCESS).then_some(pages * page)
}

/// Disk and memory. The level is the one that the system tells to programs that
/// ask to be warned (DISPATCH_SOURCE_TYPE_MEMORYPRESSURE).
pub fn pressure() -> [Option<Pressure>; 2] {
    let level = match sysctl::<libc::c_int>(c"kern.memorystatus_vm_pressure_level") {
        Some(1) => Some(Level::Normal),
        Some(2) => Some(Level::Warning),
        Some(4) => Some(Level::Critical),
        _ => None,
    };
    [None, level.map(Pressure::Level)]
}

#[cfg(feature = "tui")]
pub fn load() -> Option<String> {
    let mut l = [0f64; 3];
    let n = unsafe { libc::getloadavg(l.as_mut_ptr(), 3) };
    let [a, b, c] = l;
    (n == 3).then(|| format!("{a:.2} {b:.2} {c:.2}"))
}

/// macOS has no such folder.
pub(super) fn run_folder() -> Option<PathBuf> {
    None
}

// ---- descriptors -----------------------------------------------------------

fn set_flag(fd: RawFd, get: libc::c_int, set: libc::c_int, flag: libc::c_int) -> io::Result<()> {
    let old = check(unsafe { libc::fcntl(fd, get) })?;
    check(unsafe { libc::fcntl(fd, set, old | flag) }).map(drop)
}

pub(super) fn raw_pipe() -> io::Result<[RawFd; 2]> {
    let mut fds = [0; 2];
    check(unsafe { libc::pipe(fds.as_mut_ptr()) })?;
    for fd in fds {
        set_flag(fd, libc::F_GETFD, libc::F_SETFD, libc::FD_CLOEXEC)?;
    }
    Ok(fds)
}

/// An event queue of the kernel, closed on exec.
struct Queue(OwnedFd);

const NOTHING: libc::kevent =
    libc::kevent { ident: 0, filter: 0, flags: 0, fflags: 0, data: 0, udata: std::ptr::null_mut() };

impl Queue {
    fn new() -> io::Result<Queue> {
        let fd = unsafe { OwnedFd::from_raw_fd(check(libc::kqueue())?) };
        set_flag(fd.as_raw_fd(), libc::F_GETFD, libc::F_SETFD, libc::FD_CLOEXEC)?;
        Ok(Queue(fd))
    }

    /// Tell us each time that this happens.
    fn add(&self, ident: usize, filter: i16, what: u32) -> io::Result<()> {
        let e = libc::kevent { ident, filter, flags: libc::EV_ADD | libc::EV_CLEAR, fflags: what, ..NOTHING };
        let none = std::ptr::null_mut();
        check(unsafe { libc::kevent(self.0.as_raw_fd(), &e, 1, none, 0, std::ptr::null()) }).map(drop)
    }

    /// Take the events that are there. Without a time it waits for one.
    fn take<'a>(&self, room: &'a mut [libc::kevent], ms: Option<i64>) -> &'a [libc::kevent] {
        let t = ms.map(|ms| libc::timespec { tv_sec: ms / 1000, tv_nsec: ms % 1000 * 1_000_000 });
        let t = t.as_ref().map_or(std::ptr::null(), |t| t as *const _);
        let most = libc::c_int::try_from(room.len()).unwrap_or(0);
        let n = unsafe { libc::kevent(self.0.as_raw_fd(), std::ptr::null(), 0, room.as_mut_ptr(), most, t) };
        room.get(..usize::try_from(n).unwrap_or(0)).unwrap_or(&[])
    }
}

/// Wakes us when another build writes the state, or when our build takes a
/// thread from its job server.
pub struct Watch {
    queue: Queue,
    /// Only for the events.
    _state: std::fs::File,
}

impl Watch {
    /// Look at the pool at least this often, even if nothing woke us. Nothing
    /// tells us here that the kernel dropped the locks of a build that died.
    pub const TICK_MS: u64 = 250;

    pub fn new(state: &Path, jobs: &JobServer) -> io::Result<Watch> {
        let queue = Queue::new()?;
        let file = std::fs::File::open(state)?;
        queue.add(file.as_raw_fd() as usize, libc::EVFILT_VNODE, libc::NOTE_WRITE | libc::NOTE_EXTEND)?;
        // There is room to write: comes again each time that a reader makes room.
        queue.add(jobs.fd() as usize, libc::EVFILT_WRITE, 0)?;
        Ok(Watch { queue, _state: file })
    }

    /// Empty the event queue; true if one of the events was for the job server.
    pub fn drain(&self) -> bool {
        let mut room = [NOTHING; 8];
        // Each source gives at most one event, so one look is enough.
        self.queue.take(&mut room, Some(0)).iter().any(|e| e.filter == libc::EVFILT_WRITE)
    }

    pub fn wake(&self) -> Wake {
        Wake(self.queue.0.as_raw_fd())
    }
}

/// Wait until the other side of a terminal is gone.
#[cfg(feature = "tui")]
pub(super) fn wait_for_hangup(fd: RawFd) {
    let Ok(queue) = Queue::new() else { return };
    if queue.add(fd as usize, libc::EVFILT_READ, 0).is_err() {
        return;
    }
    let mut room = [NOTHING; 1];
    // Keys that nobody has read yet are an event too, but without this flag.
    while !queue.take(&mut room, None).iter().any(|e| e.flags & libc::EV_EOF != 0) {}
}

// ---- signals ---------------------------------------------------------------

pub(super) struct Signal {
    pub number: i32,
    /// Sent by a process with kill(); false for Ctrl-C and the like, which the
    /// terminal sends to the whole foreground group by itself.
    pub from_process: bool,
}

/// Where the handler writes. One for each process.
static TELL: AtomicI32 = AtomicI32::new(-1);

/// Writes two bytes into our own pipe. write(2) is safe in a handler.
extern "C" fn on_signal(number: libc::c_int, info: *mut libc::siginfo_t, _: *mut libc::c_void) {
    unsafe {
        let error = *libc::__error();
        let from_process = !info.is_null() && (*info).si_pid != 0;
        let b = [number as u8, u8::from(from_process)];
        libc::write(TELL.load(Ordering::Relaxed), b.as_ptr().cast(), b.len());
        *libc::__error() = error;
    }
}

pub(super) struct Signals {
    read: OwnedFd,
    _tell: OwnedFd,
}

pub(super) enum Fork {
    Parent(i32),
    Child(Signals),
}

/// The signals that we handle.
fn ours() -> impl Iterator<Item = i32> {
    FORWARD.into_iter().chain([libc::SIGCHLD])
}

/// Hold all our signals back while this lives.
struct Quiet(u64);

impl Quiet {
    fn now() -> Quiet {
        Quiet(mask_change(libc::SIG_BLOCK, &ours().collect::<Vec<_>>()))
    }
}

impl Drop for Quiet {
    fn drop(&mut self) {
        set_mask(self.0);
    }
}

fn set_mask(bits: u64) {
    let sigs: Vec<i32> = (1..SIGNALS).filter(|s| bits >> s & 1 == 1).collect();
    mask_change(libc::SIG_SETMASK, &sigs);
}

impl Signals {
    pub fn take() -> io::Result<Signals> {
        let _quiet = Quiet::now();
        let signals = Self::open()?;
        for s in ours() {
            unsafe {
                let mut old: libc::sigaction = std::mem::zeroed();
                check(libc::sigaction(s, std::ptr::null(), &mut old))?;
                // What the caller ignores (nohup), the command must ignore too. A
                // caller that ignores SIGCHLD would make our children vanish unseen.
                if old.sa_sigaction == libc::SIG_IGN && s != libc::SIGCHLD {
                    continue;
                }
                let mut new: libc::sigaction = std::mem::zeroed();
                let handler: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) = on_signal;
                new.sa_sigaction = handler as libc::sighandler_t;
                new.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
                libc::sigfillset(&mut new.sa_mask);
                check(libc::sigaction(s, &new, std::ptr::null_mut()))?;
            }
        }
        Ok(signals)
    }

    /// The pipe for this process. From now on the handler writes there.
    fn open() -> io::Result<Signals> {
        let [read, tell] = raw_pipe()?;
        for fd in [read, tell] {
            set_flag(fd, libc::F_GETFL, libc::F_SETFL, libc::O_NONBLOCK)?;
        }
        TELL.store(tell, Ordering::Relaxed);
        Ok(unsafe { Signals { read: OwnedFd::from_raw_fd(read), _tell: OwnedFd::from_raw_fd(tell) } })
    }

    pub fn next(&self) -> Option<Signal> {
        let mut b = [0u8; 2];
        let n = unsafe { libc::read(self.read.as_raw_fd(), b.as_mut_ptr().cast(), b.len()) };
        let [number, from_process] = b;
        (n == 2).then(|| Signal { number: i32::from(number), from_process: from_process != 0 })
    }

    pub fn wake(&self) -> Wake {
        Wake(self.read.as_raw_fd())
    }

    /// Split this process in two. The child reads its own signals. Only call it
    /// while the process has one thread.
    pub fn fork(&self) -> io::Result<Fork> {
        // The child must not write into the pipe of its parent.
        let _quiet = Quiet::now();
        match check(unsafe { libc::fork() })? {
            0 => Self::open().map(Fork::Child),
            pid => Ok(Fork::Parent(pid)),
        }
    }
}

/// In a new process, before exec: no signal is blocked.
#[cfg(feature = "tui")]
pub(super) fn prepare_helper() {
    set_mask(0);
}

// ---- processes -------------------------------------------------------------

fn info(pid: i32) -> Option<libc::proc_bsdinfo> {
    let mut i: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = size_of_val(&i) as libc::c_int;
    let n = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut i).cast(), size) };
    (n == size && i.pbi_status != libc::SZOMB).then_some(i)
}

/// Text up to its first zero byte.
fn text(c: &[libc::c_char]) -> Vec<u8> {
    c.iter().take_while(|c| **c != 0).map(|c| *c as u8).collect()
}

/// Call something that fills a list of process numbers, with enough room.
fn pids(list: impl Fn(*mut libc::c_void, libc::c_int) -> libc::c_int, room: usize) -> Vec<i32> {
    let mut all = vec![0i32; room];
    let bytes = libc::c_int::try_from(room * size_of::<i32>()).unwrap_or(0);
    if list(all.as_mut_ptr().cast(), bytes) <= 0 {
        return Vec::new();
    }
    all.retain(|p| *p > 0);
    all
}

#[cfg_attr(not(feature = "tui"), allow(dead_code))]
pub fn processes() -> Vec<Process> {
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    let room = usize::try_from(count).unwrap_or(0) + 256;
    pids(|b, n| unsafe { libc::proc_listallpids(b, n) }, room)
        .into_iter()
        .filter_map(|pid| {
            let i = info(pid)?;
            let name = [text(&i.pbi_name), text(&i.pbi_comm)].into_iter().find(|n| !n.is_empty())?;
            Some(Process { pid, ppid: i.pbi_ppid as i32, name: String::from_utf8_lossy(&name).into_owned() })
        })
        .collect()
}

fn children(pid: i32) -> Vec<i32> {
    pids(|b, n| unsafe { libc::proc_listchildpids(pid, b, n) }, 4096)
}

/// Is it stopped, for example with Ctrl-Z?
pub fn is_stopped(pid: i32) -> bool {
    info(pid).is_some_and(|i| i.pbi_status == libc::SSTOP)
}

/// The folder in which a process works.
pub fn folder_of(pid: i32) -> Option<PathBuf> {
    let mut i: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let size = size_of_val(&i) as libc::c_int;
    let n = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDVNODEPATHINFO, 0, (&raw mut i).cast(), size) };
    let path = text(i.pvi_cdir.vip_path.as_flattened());
    (n == size && !path.is_empty()).then(|| PathBuf::from(OsString::from_vec(path)))
}

/// All processes that came from this one.
///
/// A process that loses its parent goes to launchd here, and then nothing tells
/// where it came from. So a thread writes down each new process at once: the
/// kernel reports every fork and every end of the ones that we know.
pub(super) struct Family(Option<Arc<Known>>);

struct Known {
    queue: Queue,
    pids: Mutex<HashSet<i32>>,
}

impl Known {
    fn pids(&self) -> MutexGuard<'_, HashSet<i32>> {
        self.pids.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Know this process and all below it.
    fn add(&self, pid: i32) {
        let mut new = vec![pid];
        while let Some(pid) = new.pop() {
            if self.pids().contains(&pid) {
                continue;
            }
            // First the watch, then the list: so no child is born unseen.
            if self.queue.add(pid as usize, libc::EVFILT_PROC, libc::NOTE_FORK | libc::NOTE_EXIT).is_ok() {
                self.pids().insert(pid);
                new.extend(children(pid));
            }
        }
    }

    fn follow(&self) {
        let mut room = [NOTHING; 64];
        loop {
            for e in self.queue.take(&mut room, None) {
                let pid = e.ident as i32;
                if e.fflags & libc::NOTE_FORK != 0 {
                    children(pid).into_iter().for_each(|c| self.add(c));
                }
                if e.fflags & libc::NOTE_EXIT != 0 {
                    // Its number can come back for another process.
                    self.pids().remove(&pid);
                }
            }
        }
    }
}

impl Family {
    pub fn new() -> Family {
        let known = Queue::new().map(|queue| Arc::new(Known { queue, pids: Mutex::default() }));
        Family(known.ok())
    }

    /// Follow this child from now on. Starts a thread.
    pub fn add(&self, pid: i32) {
        let Some(known) = &self.0 else { return };
        known.add(pid);
        let k = known.clone();
        let follow = move || {
            // The signals of this process are for the first thread. Ctrl-Z must
            // not stop us through this one while that one holds it back.
            let all: Vec<i32> = ours().chain([libc::SIGTSTP]).collect();
            mask_change(libc::SIG_BLOCK, &all);
            k.follow();
        };
        let _ = std::thread::Builder::new().name("family".into()).stack_size(64 << 10).spawn(follow);
    }

    /// The living ones, but not those that made their own session.
    pub fn living(&self) -> Vec<i32> {
        let Some(known) = &self.0 else { return Vec::new() };
        let session = unsafe { libc::getsid(0) };
        let now: Vec<i32> = known.pids().iter().copied().collect();
        // The thread may be a moment behind.
        now.iter().flat_map(|p| children(*p)).for_each(|c| known.add(c));
        let now: Vec<i32> = known.pids().iter().copied().collect();
        now.into_iter().filter(|p| info(*p).is_some() && unsafe { libc::getsid(*p) } == session).collect()
    }
}

// ---- starting the command ----------------------------------------------------

/// Only Linux needs help for the start of a command.
pub fn helper(_args: &[OsString]) -> Option<Exit> {
    None
}

pub(super) fn start_command(
    _bounds: Option<Bounds>,
    command: &[OsString],
    env: &[(&str, String)],
    _signals: &Signals,
) -> Result<io::Result<i32>, String> {
    let (program, args) = command.split_first().ok_or("no command")?;
    let mut c = Command::new(program);
    c.args(args).envs(env.iter().map(|(k, v)| (k, v)));
    // Until exec the new process has our handlers. They must not run there.
    let quiet = Quiet::now();
    let old = quiet.0;
    unsafe {
        c.pre_exec(move || {
            for s in FORWARD.into_iter().chain([libc::SIGCHLD]) {
                let mut now: libc::sigaction = std::mem::zeroed();
                check(libc::sigaction(s, std::ptr::null(), &mut now))?;
                if now.sa_sigaction != libc::SIG_IGN {
                    libc::signal(s, libc::SIG_DFL);
                }
            }
            set_mask(old);
            Ok(())
        });
    }
    Ok(c.spawn().map(|child| child.id() as i32))
}

/// Nothing here ends a build for its memory.
pub(super) fn explain_kill(_bounds: Option<Bounds>) {}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn until(what: &str, mut ok: impl FnMut() -> bool) {
        let begin = Instant::now();
        while !ok() {
            assert!(begin.elapsed() < Duration::from_secs(20), "never happened: {what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn the_machine_has_sane_numbers() {
        let (total, free) = (total_memory().unwrap(), available_memory().unwrap());
        assert!(total >= 1 << 30 && free > 0 && free <= total, "{free} of {total}");
        assert!(matches!(pressure(), [None, Some(Pressure::Level(_))]));
        #[cfg(feature = "tui")]
        assert_eq!(load().unwrap().split(' ').filter(|n| n.parse::<f64>().is_ok()).count(), 3);
    }

    #[test]
    fn it_knows_its_own_process() {
        let me = std::process::id() as i32;
        let parent = unsafe { libc::getppid() };
        let all = processes();
        assert_eq!(all.iter().find(|p| p.pid == me).unwrap().ppid, parent);
        assert!(!is_stopped(me));
        assert_eq!(folder_of(me).unwrap().canonicalize().unwrap(), std::env::current_dir().unwrap());
        assert!(folder_of(0).is_none() && info(i32::MAX).is_none());
    }

    #[test]
    fn a_read_of_the_pipe_and_a_write_of_the_state_wake_the_watch() {
        let dir = std::env::temp_dir().join(format!("buildq-watch-{}", std::process::id()));
        super::super::private_folder(&dir).unwrap();
        let state = super::super::open_shared(&dir.join("state")).unwrap();
        let jobs = JobServer::new(&dir, 0).unwrap();
        let watch = Watch::new(&dir.join("state"), &jobs).unwrap();
        let woken = || super::super::unix::poll([watch.wake().0], 5000) == [true];
        assert!(jobs.put() && jobs.put());
        while super::super::unix::poll([watch.wake().0], 100) == [true] {
            watch.drain();
        }
        assert_eq!(jobs.unread(), 2);
        assert!(jobs.take());
        assert!(woken() && watch.drain(), "a read of the pipe");
        assert_eq!(jobs.unread(), 1);
        super::super::write_all_at(&state, b"x", 5000).unwrap();
        assert!(woken() && !watch.drain(), "a write of the state");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A busy build reads a byte again as soon as it has given it back. How often
    /// does it win against `rivals` of our readers?
    fn lost_races(name: &str, rivals: usize) -> Vec<usize> {
        use std::io::{Read, Write};
        let dir = std::env::temp_dir().join(format!("buildq-{name}-{}", std::process::id()));
        super::super::private_folder(&dir).unwrap();
        let lost = (0..60)
            .map(|slot| {
                let mut jobs = JobServer::new(&dir, slot).unwrap();
                let path = jobs.auth().strip_prefix("fifo:").unwrap().to_string();
                let turns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let count = turns.clone();
                assert!(jobs.put());
                std::thread::spawn(move || {
                    let mut pipe = std::fs::OpenOptions::new().read(true).write(true).open(path).unwrap();
                    while pipe.read_exact(&mut [0]).is_ok() {
                        count.fetch_add(1, Ordering::Relaxed);
                        std::thread::sleep(Duration::from_millis(2));
                        pipe.write_all(b"+").unwrap();
                    }
                });
                until("the build is busy", || turns.load(Ordering::Relaxed) > 0);
                jobs.catch(rivals);
                std::thread::sleep(Duration::from_millis(1));
                let before = turns.load(Ordering::Relaxed);
                until("we get the byte", || jobs.caught() > 0);
                turns.load(Ordering::Relaxed) - before
            })
            .collect();
        std::fs::remove_dir_all(dir).unwrap();
        lost
    }

    #[test]
    fn a_busy_build_does_not_keep_a_byte_from_us() {
        use std::io::Write;
        let [one, four] = [("one", 1), ("four", 4)].map(|(n, r)| lost_races(n, r));
        // Not captured, so that the log of the CI has the numbers.
        let text = format!("lost races against 1 reader: {one:?}\nagainst 4 readers: {four:?}\n");
        std::io::stderr().write_all(text.as_bytes()).unwrap();
        assert!(four.iter().all(|n| *n <= 10), "{four:?}");
    }

    #[test]
    fn a_thread_that_blocks_a_signal_does_not_block_it_for_the_others() {
        let blocked = || mask_change(libc::SIG_BLOCK, &[]) >> libc::SIGUSR2 & 1 == 1;
        let (tell, hear) = std::sync::mpsc::channel::<()>();
        let (ready, wait) = std::sync::mpsc::channel();
        let t = std::thread::spawn(move || {
            mask_change(libc::SIG_BLOCK, &[libc::SIGUSR2]);
            ready.send(blocked()).unwrap();
            let _ = hear.recv();
        });
        assert!(wait.recv().unwrap() && !blocked());
        drop(tell);
        t.join().unwrap();
    }

    #[test]
    fn the_family_knows_a_process_that_lost_its_parent() {
        let family = Family::new();
        let mut c = Command::new("sh").args(["-c", "(sleep 600 & sleep 0.2) & sleep 600"]).spawn().unwrap();
        family.add(c.id() as i32);
        let orphan = || {
            let all = processes();
            let mine = family.living();
            all.iter().find(|p| p.ppid == 1 && mine.contains(&p.pid)).map(|p| p.pid)
        };
        until("the orphan is known", || orphan().is_some());
        c.kill().unwrap();
        c.wait().unwrap();
        for pid in family.living() {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        until("all are gone", || family.living().is_empty());
    }
}
