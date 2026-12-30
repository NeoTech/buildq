//! Windows: byte range locks, a named semaphore as the job server, and a job
//! object that ends a build with its buildq (see LockFileEx, "Semaphore
//! Objects", "Job Objects" and SetConsoleCtrlHandler in the Windows API
//! documentation of Microsoft).
//!
//! One process is enough here: the kernel ends everything in the job when the
//! last handle of the job is closed, and that also happens when buildq is killed.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::{FileExt, MetadataExt};
use std::os::windows::io::AsRawHandle;
#[cfg(feature = "tui")]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
#[cfg(feature = "tui")]
use std::process::Stdio;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_DELETE_PENDING, ERROR_IO_PENDING,
    ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION, HANDLE, INVALID_HANDLE_VALUE, STATUS_CONTROL_C_EXIT, WAIT_ABANDONED,
    WAIT_FAILED, WAIT_OBJECT_0,
};
#[cfg(any(feature = "tui", feature = "cluster"))]
use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows_sys::Win32::Storage::FileSystem::{
    LockFileEx, UnlockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::Console::{
    SetConsoleCtrlHandler, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::JobObjects::*;
use windows_sys::Win32::System::Memory::{
    CreateMemoryResourceNotification, HighMemoryResourceNotification, LowMemoryResourceNotification,
    QueryMemoryResourceNotification,
};
use windows_sys::Win32::System::SystemInformation::{GetTickCount64, GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::System::IO::{CreateIoCompletionPort, GetQueuedCompletionStatus, OVERLAPPED};
use windows_sys::Win32::UI::Shell::{FOLDERID_LocalAppData, SHGetKnownFolderPath};

use super::{code_for, Bounds, Exit, Freezer, Process, Started};
use crate::brake::{Level, Pressure};
use crate::say;

fn check(ok: BOOL) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain([0]).collect()
}

/// A handle of the kernel, closed on drop. Children do not get it.
struct Handle(HANDLE);

// The kernel objects behind our handles may be used from every thread.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

impl Handle {
    fn new(h: HANDLE) -> io::Result<Handle> {
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            Err(io::Error::last_os_error())
        } else {
            Ok(Handle(h))
        }
    }

    /// An event that stays set until somebody resets it.
    fn event() -> io::Result<Handle> {
        Handle::new(unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) })
    }

    /// Wait for this one. False when it did not come in time.
    fn wait(&self, ms: u32) -> bool {
        unsafe { WaitForSingleObject(self.0, ms) == WAIT_OBJECT_0 }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

// ---- the machine -----------------------------------------------------------

/// Can this system tell how much work waits for the disk?
#[cfg(feature = "tui")]
pub const MEASURES_DISK: bool = false;

/// The job server has a name of its own, so the state folder may have a space.
pub const STATE_PATH_TRAVELS: bool = false;

/// See `no_effect`.
pub fn disk_temperature() -> Option<f64> {
    None
}

/// Why a setting does nothing on this system.
pub fn no_effect(setting: &str) -> Option<&'static str> {
    match setting {
        "disk_pressure_high" | "disk_pressure_low" => Some("buildq cannot measure disk pressure on Windows"),
        "disk_temp_high" | "disk_temp_low" => Some("buildq cannot read the temperature of a disk on Windows"),
        "memory_pressure_high" | "memory_pressure_low" | "pressure_high" | "pressure_low" => {
            Some("Windows tells memory pressure in levels, so only `off` counts")
        }
        "memory_high" => Some("Windows cannot slow a build down for its memory"),
        "min_free_processors" => Some("buildq cannot count the free processors on Windows yet"),
        "processors_per_run" => Some("buildq cannot do this on Windows yet"),
        "max_load" => Some("Windows has no load average"),
        "box_image" | "box_dir" | "box_program" | "box_args" => Some("a box works only on Linux"),
        "swap_max" => Some("on Windows, memory_max counts memory and swap together"),
        _ => None,
    }
}

/// See `no_effect`.
pub fn box_limits() -> Option<Vec<String>> {
    None
}

/// See `no_effect`.
pub fn use_processors(_n: usize, _others: &[i32]) -> io::Result<()> {
    Ok(())
}

/// Processors of the machine that are switched on, in all groups.
pub fn processors() -> usize {
    usize::try_from(unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) }).unwrap_or(1).max(1)
}

/// Milliseconds since boot, sleep included. The same for all processes.
pub fn now_ms() -> u64 {
    unsafe { GetTickCount64() }
}

fn memory() -> Option<MEMORYSTATUSEX> {
    let mut m = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    check(unsafe { GlobalMemoryStatusEx(&mut m) }).ok().map(|()| m)
}

pub fn total_memory() -> Option<u64> {
    memory().map(|m| m.ullTotalPhys)
}

/// Memory that a program can get without swapping.
pub fn available_memory() -> Option<u64> {
    memory().map(|m| m.ullAvailPhys)
}

/// Disk and memory. Windows itself says when its memory is low and when it is
/// high; between the two is our "warning".
pub fn pressure() -> [Option<Pressure>; 2] {
    static LOW_HIGH: OnceLock<Option<[Handle; 2]>> = OnceLock::new();
    let both = LOW_HIGH.get_or_init(|| {
        let open = |kind| Handle::new(unsafe { CreateMemoryResourceNotification(kind) }).ok();
        Some([open(LowMemoryResourceNotification)?, open(HighMemoryResourceNotification)?])
    });
    let is = |h: &Handle| {
        let mut on = 0;
        check(unsafe { QueryMemoryResourceNotification(h.0, &mut on) }).ok().map(|()| on != 0)
    };
    let level = both.as_ref().and_then(|[low, high]| {
        Some(match (is(low)?, is(high)?) {
            (true, _) => Level::Critical,
            (_, true) => Level::Normal,
            _ => Level::Warning,
        })
    });
    [None, level.map(Pressure::Level)]
}

/// See `no_effect`.
pub fn processor_times() -> Option<super::ProcessorTimes> {
    None
}

/// Windows has no such number.
pub fn load() -> Option<[f64; 3]> {
    None
}

/// Bytes that a normal user can still write on the disk of `p`.
#[cfg(any(feature = "tui", feature = "cluster"))]
pub fn disk_free(p: &Path) -> Option<u64> {
    let mut free = 0u64;
    let none = std::ptr::null_mut();
    check(unsafe { GetDiskFreeSpaceExW(wide(p.as_os_str()).as_ptr(), &mut free, none, none) }).ok().map(|()| free)
}

// ---- for the cluster ---------------------------------------------------------

/// Characters that a file name from another machine must not have here. With a
/// `:` a name could mean another drive.
#[cfg(feature = "cluster")]
pub const ODD_IN_NAMES: &[char] = &[':', '*', '?', '"', '<', '>', '|'];

/// The name of this machine in its network.
#[cfg(feature = "cluster")]
pub fn host_name() -> Option<String> {
    std::env::var("COMPUTERNAME").ok().filter(|n| !n.is_empty())
}

/// The profile of a user is closed to other users by inheritance. Not checked.
#[cfg(feature = "cluster")]
pub fn only_owner_reads(p: &Path) -> io::Result<bool> {
    std::fs::metadata(p).map(|_| true)
}

/// Windows has no such bit: the ending of the name says it.
#[cfg(feature = "cluster")]
pub fn is_executable(_: &std::fs::Metadata) -> bool {
    false
}

#[cfg(feature = "cluster")]
pub fn set_executable(_: &Path, _: bool) -> io::Result<()> {
    Ok(())
}

/// Needs the developer mode of Windows, or the right to make links.
#[cfg(feature = "cluster")]
pub fn make_link(to: &Path, at: &Path) -> io::Result<()> {
    std::os::windows::fs::symlink_file(to, at)
}

/// A UDP socket on this port. Only one program of the machine can have it.
#[cfg(feature = "cluster")]
pub fn udp_shared(port: u16) -> io::Result<std::net::UdpSocket> {
    std::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, port))
}

/// Windows has no signals: the caller ends the process.
#[cfg(feature = "cluster")]
pub fn pass_signal(_pid: u32, _number: i32) -> bool {
    false
}

/// How a process ended.
#[cfg(feature = "cluster")]
pub fn code_of(status: std::process::ExitStatus) -> i32 {
    status.code().unwrap_or(crate::run::FAILED)
}

// ---- where the files are -----------------------------------------------------

type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

fn folder(env: Env, name: &str) -> Option<PathBuf> {
    env(name).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// The home folder of the user.
pub fn home(env: Env) -> Option<PathBuf> {
    folder(env, "USERPROFILE")
}

/// The folder in which programs keep their settings.
pub fn config_home(env: Env) -> Option<PathBuf> {
    folder(env, "APPDATA").or_else(|| home(env).map(|h| h.join("AppData").join("Roaming")))
}

/// The folder in which programs keep their logs.
pub fn log_home(env: Env, home: Option<&Path>) -> Option<PathBuf> {
    folder(env, "LOCALAPPDATA").or_else(|| home.map(|h| h.join("AppData").join("Local")))
}

/// The folder in which programs keep what they can make again.
pub fn cache_home(env: Env, home: Option<&Path>) -> Option<PathBuf> {
    folder(env, "LOCALAPPDATA").or_else(|| home.map(|h| h.join("AppData").join("Local")))
}

/// The folder of the shared state, if no setting names one. All builds of the
/// user must find the same one, so this asks Windows and not the environment.
pub fn state_folder(home: Option<&Path>) -> Option<PathBuf> {
    let local = unsafe {
        let mut p = std::ptr::null_mut();
        let ok = SHGetKnownFolderPath(&FOLDERID_LocalAppData, 0, std::ptr::null_mut(), &mut p) >= 0;
        let found = (ok && !p.is_null()).then(|| {
            let len = (0..).take_while(|i| *p.add(*i) != 0).count();
            PathBuf::from(OsString::from_wide(std::slice::from_raw_parts(p, len)))
        });
        CoTaskMemFree(p.cast());
        found
    };
    let local = local.or_else(|| home.map(|h| h.join("AppData").join("Local")))?;
    Some(local.join("buildq").join("run"))
}

// ---- files -------------------------------------------------------------------

/// Make a folder. In the profile of the user it is private by inheritance.
pub fn private_folder(p: &Path) -> io::Result<()> {
    std::fs::create_dir_all(p)
}

/// A file with locks on single bytes.
///
/// The locks belong to this handle, and Windows frees them with it. It also
/// lets the same handle put a second lock on its own bytes, and would then free
/// the first one with the wrong call. So we write down which bytes are ours and
/// never ask for those.
pub struct LockFile {
    file: File,
    mine: Mutex<BTreeSet<i64>>,
}

impl LockFile {
    fn new(file: File) -> LockFile {
        LockFile { file, mine: Mutex::default() }
    }

    fn mine(&self) -> MutexGuard<'_, BTreeSet<i64>> {
        self.mine.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Lock some bytes. False when somebody else has a lock there.
    fn lock(&self, from: i64, to: i64, kind: u32) -> io::Result<bool> {
        let (mut at, len) = place(from, to);
        let flags = kind | LOCKFILE_FAIL_IMMEDIATELY;
        match check(unsafe { LockFileEx(self.file.as_raw_handle(), flags, 0, len, 0, &mut at) }) {
            Ok(()) => Ok(true),
            Err(e)
                if e.raw_os_error().is_some_and(|c| [ERROR_LOCK_VIOLATION, ERROR_IO_PENDING].contains(&(c as u32))) =>
            {
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    fn free(&self, from: i64, to: i64) -> io::Result<()> {
        let (mut at, len) = place(from, to);
        check(unsafe { UnlockFileEx(self.file.as_raw_handle(), 0, len, 0, &mut at) })
    }

    /// Does somebody else hold a lock on these bytes, where none is ours? There
    /// is no question for that, so take a shared lock for a moment.
    fn foreign(&self, from: i64, to: i64) -> bool {
        match self.lock(from, to, 0) {
            Ok(true) => {
                let _ = self.free(from, to);
                false
            }
            Ok(false) => true,
            Err(_) => false,
        }
    }
}

fn place(from: i64, to: i64) -> (OVERLAPPED, u32) {
    let mut o = OVERLAPPED::default();
    o.Anonymous.Anonymous.Offset = from as u32;
    o.Anonymous.Anonymous.OffsetHigh = (from >> 32) as u32;
    (o, u32::try_from(to - from).unwrap_or(1).max(1))
}

/// Open a file to read and write it, and make it if there is none.
pub fn open_shared(p: &Path) -> io::Result<LockFile> {
    OpenOptions::new().read(true).write(true).create(true).truncate(false).open(p).map(LockFile::new)
}

/// Open it only to look.
pub fn open_to_look(p: &Path) -> io::Result<LockFile> {
    File::open(p).map(LockFile::new)
}

/// A new, empty file in the place of an old one.
pub fn create_private(p: &Path) -> io::Result<File> {
    File::create(p)
}

/// Every write goes to the end of the file, in one piece.
pub fn open_log(p: &Path) -> io::Result<File> {
    OpenOptions::new().append(true).create(true).open(p)
}

pub fn read_at(f: &LockFile, b: &mut [u8], at: u64) -> io::Result<usize> {
    f.file.seek_read(b, at)
}

pub fn write_all_at(f: &LockFile, mut b: &[u8], mut at: u64) -> io::Result<()> {
    while !b.is_empty() {
        let n = f.file.seek_write(b, at)?;
        b = b.get(n..).filter(|_| n > 0).ok_or(io::ErrorKind::WriteZero)?;
        at += n as u64;
    }
    Ok(())
}

/// Changes when somebody writes or replaces the file. Follows a link.
pub type Stamp = (u64, u64, u64);

pub fn stamp(p: &Path) -> Option<Stamp> {
    let m = std::fs::metadata(p).ok()?;
    Some((m.last_write_time(), m.creation_time(), m.file_size()))
}

/// Who may read and write a file. Here a new file gets that from its folder.
#[derive(Clone, Copy)]
pub struct Access;

pub fn access(_: &Path) -> Access {
    Access
}

/// Windows refuses to open or rename a file for a moment while another program
/// replaces it, or while a virus scanner or an editor has it open. So try again
/// for half a second.
pub fn patient<T>(mut f: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let begin = Instant::now();
    loop {
        match f() {
            Err(e) if in_use(&e) && begin.elapsed() < Duration::from_millis(500) => {
                std::thread::sleep(Duration::from_millis(5));
            }
            result => return result,
        }
    }
}

/// The file itself, behind all links. It need not be there.
///
/// Not with canonicalize(): that opens the file and then asks for its name. If
/// somebody replaces the file in between, the answer is the name of the deleted one.
pub fn real_path(p: &Path) -> io::Result<PathBuf> {
    let mut p = std::path::absolute(p)?;
    for _ in 0..40 {
        let link = match patient(|| p.symlink_metadata()) {
            Ok(m) => m.is_symlink(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(e),
        };
        let folder = p.parent().map(Path::to_path_buf).unwrap_or_default();
        if !link {
            // Nobody replaces the folder.
            return Ok(match (std::fs::canonicalize(&folder), p.file_name()) {
                (Ok(f), Some(name)) => f.join(name),
                _ => p,
            });
        }
        p = folder.join(std::fs::read_link(&p)?);
    }
    Err(io::Error::other("too many links"))
}

fn in_use(e: &io::Error) -> bool {
    let all = [ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, ERROR_DELETE_PENDING];
    all.iter().any(|n| e.raw_os_error() == Some(*n as i32))
}

/// Put this text into the file `new`, which must not exist, and then give it the
/// name `path`. Others see the old file or the new one, never a part of it.
pub fn replace(new: &Path, path: &Path, text: &str, _: Access) -> io::Result<()> {
    let mut f = OpenOptions::new().write(true).create_new(true).open(new)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    drop(f);
    patient(|| std::fs::rename(new, path))
}

// ---- locks -----------------------------------------------------------------

/// Does somebody else hold a lock on one of these bytes?
pub fn any_locked(f: &LockFile, from: i64, to: i64) -> bool {
    let mine = f.mine();
    let mut at = from;
    for own in mine.range(from..to) {
        if at < *own && f.foreign(at, *own) {
            return true;
        }
        at = own + 1;
    }
    at < to && f.foreign(at, to)
}

/// Take the lock on one byte. It ends with our process, however that ends.
pub fn try_lock(f: &LockFile, at: i64) -> io::Result<bool> {
    let mut mine = f.mine();
    if mine.contains(&at) {
        return Ok(true);
    }
    for _ in 0..200 {
        if f.lock(at, at + 1, LOCKFILE_EXCLUSIVE_LOCK)? {
            mine.insert(at);
            return Ok(true);
        }
        if f.foreign(at, at + 1) {
            return Ok(false);
        }
        // Only somebody who looked, for a moment (see `foreign`).
        std::thread::yield_now();
    }
    Ok(false)
}

pub fn unlock(f: &LockFile, at: i64) -> io::Result<()> {
    if f.mine().remove(&at) {
        f.free(at, at + 1)
    } else {
        Ok(())
    }
}

/// Does somebody else hold the lock?
pub fn is_locked(f: &LockFile, at: i64) -> bool {
    any_locked(f, at, at + 1)
}

/// The lock on a folder; freed on drop.
pub struct FolderLock(Handle);

impl Drop for FolderLock {
    fn drop(&mut self) {
        unsafe { ReleaseMutex(self.0 .0) };
    }
}

/// Wait until we are the only one that has this folder locked. A folder cannot
/// be locked itself, so this is a mutex with a name made from its path.
pub fn lock_folder(p: &Path) -> io::Result<FolderLock> {
    let path = std::fs::canonicalize(p)?.to_string_lossy().to_lowercase();
    let name = format!("Global\\buildq-folder-{:016x}", crate::state::key_hash(&path));
    let mutex = Handle::new(unsafe { CreateMutexW(std::ptr::null(), 0, wide(name.as_ref()).as_ptr()) })?;
    match unsafe { WaitForSingleObject(mutex.0, INFINITE) } {
        // Abandoned: its owner was killed. The files are whole all the same.
        WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(FolderLock(mutex)),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Windows has no Ctrl-Z that stops a program.
pub fn hold_ctrl_z(_: bool) {}

// ---- waiting -----------------------------------------------------------------

/// Something that can end a `wait`.
#[derive(Clone, Copy)]
pub struct Wake(HANDLE);

impl Wake {
    pub const NEVER: Wake = Wake(std::ptr::null_mut());
}

/// Wait until one of them is ready, but not longer than this.
fn wait_for(all: &[HANDLE], ms: u64) {
    let these: Vec<HANDLE> = all.iter().copied().filter(|h| !h.is_null()).collect();
    let ms = u32::try_from(ms).unwrap_or(INFINITE - 1);
    let r = unsafe { WaitForMultipleObjects(these.len() as u32, these.as_ptr(), 0, ms) };
    if r == WAIT_FAILED {
        // Never a loop that uses a whole processor.
        std::thread::sleep(Duration::from_millis(u64::from(ms.min(50))));
    }
}

/// Windows tells nobody that a program took a thread from a semaphore, or that a
/// lock is free again. So buildq looks often, which costs very little.
pub struct Watch {
    jobs: Arc<Handle>,
    last: Cell<usize>,
}

impl Watch {
    /// Look at the pool at least this often.
    pub const TICK_MS: u64 = 50;

    pub fn new(_state: &Path, jobs: &JobServer) -> io::Result<Watch> {
        Ok(Watch { jobs: jobs.semaphore.clone(), last: Cell::new(0) })
    }

    /// True if the job server has another number of threads than at the last look.
    pub fn drain(&self) -> bool {
        let now = count(&self.jobs);
        self.last.replace(now) != now
    }

    pub fn wake(&self) -> Wake {
        Wake::NEVER
    }
}

// ---- the job server ------------------------------------------------------------

/// The job server of one build: a semaphore with a name, as cargo, rustc and GNU
/// make for Windows use it. Its count is the number of threads that are offered.
pub struct JobServer {
    semaphore: Arc<Handle>,
    name: String,
    catcher: Option<Catcher>,
}

/// The file that says the name, for `--status` and `top`.
fn name_path(dir: &Path, slot: usize) -> PathBuf {
    dir.join(format!("semaphore-{slot}"))
}

/// The count of a semaphore. Only giving something back tells it.
fn count(semaphore: &Handle) -> usize {
    let mut before = 0;
    if semaphore.wait(0) && unsafe { ReleaseSemaphore(semaphore.0, 1, &mut before) } != 0 {
        usize::try_from(before).unwrap_or(0) + 1
    } else {
        0
    }
}

impl JobServer {
    pub fn new(dir: &Path, slot: usize) -> io::Result<JobServer> {
        static NUMBER: AtomicUsize = AtomicUsize::new(0);
        // A server that a dead build started may still have the old one open, so
        // each build has a new name.
        for _ in 0..100 {
            let number = NUMBER.fetch_add(1, Ordering::Relaxed);
            let name = format!("buildq-{}-{}-{number}", std::process::id(), now_ms());
            let none = std::ptr::null();
            let h = unsafe { CreateSemaphoreW(none, 0, i32::MAX, wide(name.as_ref()).as_ptr()) };
            let old = io::Error::last_os_error().raw_os_error() == Some(ERROR_ALREADY_EXISTS as i32);
            let semaphore = Arc::new(Handle::new(h)?);
            if !old {
                std::fs::write(name_path(dir, slot), &name)?;
                return Ok(JobServer { semaphore, name, catcher: None });
            }
        }
        Err(io::ErrorKind::AlreadyExists.into())
    }

    /// The value of `--jobserver-auth`.
    pub fn auth(&self) -> String {
        self.name.clone()
    }

    /// Threads that are offered but not taken.
    pub fn unread(&self) -> usize {
        count(&self.semaphore)
    }

    /// Offer one more thread.
    pub fn put(&self) -> bool {
        unsafe { ReleaseSemaphore(self.semaphore.0, 1, std::ptr::null_mut()) != 0 }
    }

    /// Take an offer back. False when the build was faster.
    pub fn take(&self) -> bool {
        self.semaphore.wait(0)
    }

    /// Get in line for this many threads that the build gives back.
    pub fn catch(&mut self, threads: usize) {
        if self.catcher.is_none() {
            self.catcher = Catcher::new(&self.semaphore).ok();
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
        self.catcher.as_ref().map_or(Wake::NEVER, |c| Wake(c.news.0))
    }
}

/// Offered but not taken threads of another build.
pub fn offered(dir: &Path, slot: usize) -> usize {
    let Ok(name) = std::fs::read_to_string(name_path(dir, slot)) else { return 0 };
    let rights = SYNCHRONIZATION_SYNCHRONIZE | SEMAPHORE_MODIFY_STATE;
    Handle::new(unsafe { OpenSemaphoreW(rights, 0, wide(name.as_ref()).as_ptr()) }).map_or(0, |s| count(&s))
}

pub fn remove_job_server(dir: &Path, slot: usize) {
    let _ = std::fs::remove_file(name_path(dir, slot));
}

/// Threads that each wait for the semaphore once when asked. A busy build has
/// threads that sleep there, so we must be in that line too.
struct Catcher {
    ask: Arc<Handle>,
    caught: Arc<AtomicUsize>,
    news: Arc<Handle>,
    asked: usize,
}

const CATCHERS: usize = 4;

impl Catcher {
    fn new(jobs: &Arc<Handle>) -> io::Result<Catcher> {
        let none = std::ptr::null();
        let ask = Arc::new(Handle::new(unsafe { CreateSemaphoreW(none, 0, i32::MAX, std::ptr::null()) })?);
        let (caught, news) = (Arc::new(AtomicUsize::new(0)), Arc::new(Handle::event()?));
        for _ in 0..CATCHERS {
            let (jobs, ask, caught, news) = (jobs.clone(), ask.clone(), caught.clone(), news.clone());
            std::thread::Builder::new().name("catcher".into()).stack_size(64 << 10).spawn(move || {
                while ask.wait(INFINITE) && jobs.wait(INFINITE) {
                    caught.fetch_add(1, Ordering::SeqCst);
                    unsafe { SetEvent(news.0) };
                }
            })?;
        }
        Ok(Catcher { ask, caught, news, asked: 0 })
    }

    fn ask(&mut self, threads: usize) {
        while self.asked < threads.min(CATCHERS)
            && unsafe { ReleaseSemaphore(self.ask.0, 1, std::ptr::null_mut()) } != 0
        {
            self.asked += 1;
        }
    }

    fn collect(&mut self) -> usize {
        // In this order: one that comes between the two wakes us again.
        unsafe { ResetEvent(self.news.0) };
        let n = self.caught.swap(0, Ordering::SeqCst);
        self.asked = self.asked.saturating_sub(n);
        n
    }
}

// ---- Ctrl-C and the like ---------------------------------------------------------

/// What the console told us last: its number plus one, or 0.
static ASKED: AtomicU32 = AtomicU32::new(0);
static ASKED_EVENT: OnceLock<Handle> = OnceLock::new();

/// The end that Windows gives to a program after Ctrl-C.
const INTERRUPTED: Exit = Exit(super::How::Code(STATUS_CONTROL_C_EXIT));

/// Runs in a thread of its own. Every program at the console is told, so the
/// command knows it already.
unsafe extern "system" fn on_console(kind: u32) -> BOOL {
    ASKED.store(kind + 1, Ordering::SeqCst);
    if let Some(e) = ASKED_EVENT.get() {
        unsafe { SetEvent(e.0) };
    }
    if closes(kind) {
        // Windows ends us when this function returns, or after some seconds.
        std::thread::sleep(Duration::from_secs(60));
    }
    1
}

/// The console, the session or the machine goes away: there is little time.
fn closes(kind: u32) -> bool {
    matches!(kind, CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT)
}

fn listen_to_console() -> io::Result<()> {
    if ASKED_EVENT.get().is_none() {
        let _ = ASKED_EVENT.set(Handle::event()?);
        check(unsafe { SetConsoleCtrlHandler(Some(on_console), 1) })?;
    }
    Ok(())
}

/// What the console told us since the last call.
fn asked() -> Option<u32> {
    if let Some(e) = ASKED_EVENT.get() {
        unsafe { ResetEvent(e.0) };
    }
    ASKED.swap(0, Ordering::SeqCst).checked_sub(1)
}

/// Somebody asks this program to end.
#[cfg(feature = "tui")]
pub struct Stops;

#[cfg(feature = "tui")]
impl Stops {
    pub fn take() -> io::Result<Stops> {
        listen_to_console().map(|()| Stops)
    }

    /// How to end, if somebody asked for it.
    pub fn asked(&self) -> Option<Exit> {
        asked().map(|_| INTERRUPTED)
    }
}

/// Windows ends a program itself when its console goes away.
#[cfg(feature = "tui")]
pub fn end_with_terminal() -> io::Result<()> {
    Ok(())
}

// ---- processes -------------------------------------------------------------

#[cfg_attr(not(feature = "tui"), allow(dead_code))]
pub fn processes() -> Vec<Process> {
    let Ok(all) = Handle::new(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return Vec::new();
    };
    let mut e = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    let mut found = Vec::new();
    let mut more = unsafe { Process32FirstW(all.0, &mut e) };
    while more != 0 {
        let name: Vec<u16> = e.szExeFile.iter().copied().take_while(|c| *c != 0).collect();
        let name = String::from_utf16_lossy(&name).to_lowercase();
        let name = name.strip_suffix(".exe").unwrap_or(&name).to_string();
        found.push(Process { pid: e.th32ProcessID as i32, ppid: e.th32ParentProcessID as i32, name });
        more = unsafe { Process32NextW(all.0, &mut e) };
    }
    found
}

/// Windows has no such state.
pub fn is_stopped(_pid: i32) -> bool {
    false
}

/// Windows has no official way to ask that about another process.
pub fn folder_of(_pid: i32) -> Option<PathBuf> {
    None
}

/// End this process the way the build ended, so that our caller sees the same.
pub fn end_like(e: Exit) -> ! {
    std::process::exit(e.code())
}

/// How buildq ends when the command could not start.
pub fn not_started(e: &io::Error) -> Exit {
    Exit::with(code_for(e))
}

/// Start the command. Rust finds only `.exe` files by a name without an ending;
/// tools such as npm are `.cmd` files. Rust quotes the arguments for both.
fn spawn(command: &[OsString], env: &[(&str, String)]) -> io::Result<Child> {
    let (program, args) = command.split_first().ok_or(io::ErrorKind::NotFound)?;
    let go = |program: &OsStr| Command::new(program).args(args).envs(env.iter().map(|(k, v)| (k, v))).spawn();
    match go(program) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => match script(Path::new(program)) {
            Some(p) => go(p.as_os_str()),
            None => Err(e),
        },
        result => result,
    }
}

fn script(program: &Path) -> Option<PathBuf> {
    if program.extension().is_some() || program.file_name().is_none() {
        return None;
    }
    let folders = if program.parent().is_some_and(|p| !p.as_os_str().is_empty()) {
        vec![PathBuf::new()]
    } else {
        std::env::split_paths(&std::env::var_os("PATH")?).collect()
    };
    let in_folder = |f: &PathBuf| ["cmd", "bat"].map(|end| f.join(program).with_extension(end));
    folders.iter().flat_map(in_folder).find(|p| p.is_file())
}

fn exit_of(status: std::process::ExitStatus) -> Exit {
    Exit::with(status.code().unwrap_or(crate::run::FAILED))
}

/// Run a command in the place of this process. Comes back when it could not
/// start, or, as here, when it has ended: no process can become another one.
pub fn become_command(command: &[OsString]) -> io::Result<Exit> {
    listen_to_console()?;
    spawn(command, &[])?.wait().map(exit_of)
}

/// Nothing to help with at the start of a command.
pub fn helper(_args: &[OsString]) -> Option<Exit> {
    None
}

/// Run a line for the shell and read what it writes, but not longer than the
/// limit. All its processes end with it. True: it did not end in time.
#[cfg(feature = "tui")]
pub fn capture(
    line: &str,
    limit: Duration,
    stop: &std::sync::atomic::AtomicBool,
    most: usize,
) -> io::Result<(Vec<u8>, bool)> {
    use std::io::Read;
    let job = Job::new(None)?;
    let mut c = Command::new("cmd");
    // With /S, cmd takes the line between the outer quotes as it is.
    c.args(["/D", "/S", "/C"]).raw_arg(format!("\"{line}\""));
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    // Ctrl-C is for the view, not for this one.
    c.creation_flags(CREATE_NEW_PROCESS_GROUP);
    let begin = Instant::now();
    let mut child = c.spawn()?;
    let _ = job.add(child.as_raw_handle());
    let (tell, hear) = std::sync::mpsc::channel();
    if let Some(mut out) = child.stdout.take() {
        std::thread::Builder::new().name("capture".into()).spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = out.read(&mut buf) {
                let part = buf.get(..n).unwrap_or(&[]).to_vec();
                if n == 0 || tell.send(part).is_err() {
                    break;
                }
            }
        })?;
    } else {
        drop(tell);
    }
    let (mut bytes, mut late) = (Vec::new(), true);
    while begin.elapsed() < limit && !stop.load(Ordering::Relaxed) {
        match hear.recv_timeout(Duration::from_millis(100)) {
            Ok(part) if bytes.len() < most => bytes.extend(part),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            _ => {
                late = false;
                break;
            }
        }
    }
    // Closes the job, and that ends all of them.
    drop(job);
    let _ = child.kill();
    let _ = child.wait();
    Ok((bytes, late))
}

// ---- the end of a build ----------------------------------------------------------

/// From winnt.h; windows-sys does not have it.
const JOB_OBJECT_MSG_JOB_MEMORY_LIMIT: u32 = 10;

/// Leftover processes get this long to react to Ctrl-C.
const GRACE: Duration = Duration::from_secs(2);

/// The console does not know a new program at once. A Ctrl-C in this time may not
/// reach the command, so buildq must end it.
const BIRTH: Duration = Duration::from_millis(500);

/// A job object. Everything in it ends when its last handle is closed, unless
/// `release` was called.
struct Job {
    job: Handle,
    /// Where the kernel tells that the limit for the memory was reached.
    news: Option<Handle>,
}

impl Job {
    fn new(memory_max: Option<u64>) -> io::Result<Job> {
        let job = Handle::new(unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) })?;
        let mut job = Job { job, news: None };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        // A server may leave the job if it asks for that when it starts.
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        if let Some(max) = memory_max {
            limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
            limits.JobMemoryLimit = usize::try_from(max).unwrap_or(usize::MAX);
            job.news = job.listen().ok();
        }
        job.set(JobObjectExtendedLimitInformation, &limits)?;
        Ok(job)
    }

    fn listen(&self) -> io::Result<Handle> {
        let port = Handle::new(unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, std::ptr::null_mut(), 0, 1) })?;
        let to = JOBOBJECT_ASSOCIATE_COMPLETION_PORT { CompletionKey: std::ptr::null_mut(), CompletionPort: port.0 };
        self.set(JobObjectAssociateCompletionPortInformation, &to)?;
        Ok(port)
    }

    fn set<T>(&self, what: JOBOBJECTINFOCLASS, value: &T) -> io::Result<()> {
        let value: *const T = value;
        check(unsafe { SetInformationJobObject(self.job.0, what, value.cast(), size_of::<T>() as u32) })
    }

    /// 100 is a normal weight in the settings, as on Linux. Here it is 5 of 1 to 9.
    fn set_weight(&self, weight: u32) -> io::Result<()> {
        let mut rate = JOBOBJECT_CPU_RATE_CONTROL_INFORMATION {
            ControlFlags: JOB_OBJECT_CPU_RATE_CONTROL_ENABLE | JOB_OBJECT_CPU_RATE_CONTROL_WEIGHT_BASED,
            ..Default::default()
        };
        rate.Anonymous.Weight = (weight / 20).clamp(1, 9);
        self.set(JobObjectCpuRateControlInformation, &rate)
    }

    fn add(&self, process: HANDLE) -> io::Result<()> {
        check(unsafe { AssignProcessToJobObject(self.job.0, process) })
    }

    /// Did the build ask for more memory than it may have?
    fn wanted_too_much(&self) -> bool {
        let Some(news) = &self.news else { return false };
        let (mut what, mut key, mut from) = (0u32, 0usize, std::ptr::null_mut());
        while unsafe { GetQueuedCompletionStatus(news.0, &mut what, &mut key, &mut from, 0) } != 0 {
            if what == JOB_OBJECT_MSG_JOB_MEMORY_LIMIT {
                return true;
            }
        }
        false
    }

    /// The other processes in it.
    fn others(&self) -> Vec<u32> {
        const HEAD: usize = std::mem::offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList) / size_of::<usize>();
        let mut room = vec![0usize; HEAD + 4096];
        let bytes = (room.len() * size_of::<usize>()) as u32;
        let (p, none) = (room.as_mut_ptr(), std::ptr::null_mut());
        // With too little room it fails, but still gives as many as fit.
        unsafe { QueryInformationJobObject(self.job.0, JobObjectBasicProcessIdList, p.cast(), bytes, none) };
        let me = std::process::id();
        // Unused room is 0, which is no process of a user.
        room.iter().skip(HEAD).map(|p| *p as u32).filter(|p| *p != 0 && *p != me).collect()
    }

    fn end(&self, pid: u32) {
        let rights = PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION;
        let Ok(p) = Handle::new(unsafe { OpenProcess(rights, 0, pid) }) else { return };
        // The number may belong to somebody else by now.
        let mut inside = 0;
        if unsafe { IsProcessInJob(p.0, self.job.0, &mut inside) } != 0 && inside != 0 {
            unsafe { TerminateProcess(p.0, STATUS_CONTROL_C_EXIT as u32) };
        }
    }

    /// End what is left, after this time.
    fn stop_leftovers(&self, grace: Duration) {
        let begin = Instant::now();
        while begin.elapsed() < GRACE * 3 {
            let left = self.others();
            if left.is_empty() {
                return;
            }
            if begin.elapsed() >= grace {
                left.into_iter().for_each(|p| self.end(p));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        say("some processes of the build did not end");
    }

    /// The build ended by itself: a server that it started may stay, without limits.
    fn release(&self) {
        let _ = self.set(JobObjectCpuRateControlInformation, &JOBOBJECT_CPU_RATE_CONTROL_INFORMATION::default());
        let _ = self.set(JobObjectExtendedLimitInformation, &JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default());
    }
}

/// Run `build`. If this process is killed, the kernel ends the command too.
pub fn guarded(build: impl FnOnce(&mut Guard) -> Result<Exit, String>) -> Result<Exit, String> {
    listen_to_console().map_err(|e| format!("console: {e}"))?;
    build(&mut Guard { command: None, begun: Instant::now(), told_to_stop: false })
}

/// What the build has of the outside: the wishes of the user, and the command.
pub struct Guard {
    command: Option<(Job, Child)>,
    /// When the command started.
    begun: Instant,
    told_to_stop: bool,
}

impl Guard {
    /// Wait until something happens, but not longer than this.
    pub fn wait(&mut self, [a, b]: [Wake; 2], ms: u64) {
        let console = ASKED_EVENT.get().map_or(std::ptr::null_mut(), |e| e.0);
        let command = self.command.as_ref().map_or(std::ptr::null_mut(), |(_, c)| c.as_raw_handle());
        wait_for(&[console, command, a.0, b.0], ms);
    }

    /// Windows cannot let a whole build stand still.
    pub fn freezer(&self) -> Option<Freezer> {
        None
    }

    /// Did somebody ask the build to end?
    pub fn told_to_stop(&self) -> bool {
        self.told_to_stop
    }

    /// While no command runs: how to end, if we should give up.
    pub fn given_up(&mut self) -> Option<Exit> {
        asked().map(|_| INTERRUPTED)
    }

    /// Start the command, inside these bounds.
    pub fn start(
        &mut self,
        bounds: Option<Bounds>,
        command: &[OsString],
        env: &[(&str, String)],
    ) -> Result<Started, String> {
        let job = Job::new(bounds.and_then(|b| b.memory_max)).map_err(|e| format!("cannot make a job object: {e}"))?;
        if let Some(b) = bounds {
            if let Err(e) = job.set_weight(b.cpu_weight) {
                say(&format!("no processor weight for this build: {e}"));
            }
        }
        // We go into the job ourselves, and what we start is born in it. If we
        // added the command later, it could start something before that.
        job.add(unsafe { GetCurrentProcess() }).map_err(|e| format!("cannot use a job object: {e}"))?;
        match spawn(command, env) {
            Ok(child) => {
                self.command = Some((job, child));
                self.begun = Instant::now();
                Ok(Started::Running)
            }
            Err(e) => {
                job.release();
                Ok(Started::Failed(e))
            }
        }
    }

    /// After each `wait` while the command runs: see what the user wants and if
    /// the command ended. After an interruption nothing of the build is left.
    pub fn attend(&mut self) -> Option<Exit> {
        let (job, child) = self.command.as_mut()?;
        if let Some(kind) = asked() {
            self.told_to_stop = true;
            // Also one from before the start is seen here, and it is `young` too.
            let young = self.begun.elapsed() < BIRTH;
            if closes(kind) || young {
                job.stop_leftovers(if young { GRACE } else { Duration::ZERO });
                let exit = child.try_wait().ok().flatten().map_or(INTERRUPTED, exit_of);
                job.release();
                return Some(exit);
            }
        }
        let exit = exit_of(child.try_wait().ok()??);
        if self.told_to_stop || exit == INTERRUPTED {
            job.stop_leftovers(GRACE);
        }
        if exit != Exit::with(0) && job.wanted_too_much() {
            say("this build wanted more memory than it may have (setting memory_max)");
        }
        job.release();
        Some(exit)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    fn lab(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("buildq {name} {}", std::process::id()));
        private_folder(&dir).unwrap();
        dir
    }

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
        assert!(total > 1 << 30 && free > 0 && free < total, "{free} of {total}");
        assert!(processors() >= 1);
        let [disk, memory] = pressure();
        assert!(disk.is_none() && matches!(memory, Some(Pressure::Level(_))), "{memory:?}");
        let before = now_ms();
        std::thread::sleep(Duration::from_millis(50));
        assert!((30..5000).contains(&(now_ms() - before)));
        assert!(state_folder(None).unwrap().ends_with("buildq\\run"));
        let me = std::process::id() as i32;
        assert!(processes().iter().any(|p| p.pid == me && p.name.starts_with("buildq")));
    }

    #[test]
    fn a_look_at_the_locks_never_frees_our_own() {
        let dir = lab("locks");
        let (a, b) = (open_shared(&dir.join("f")).unwrap(), open_shared(&dir.join("f")).unwrap());
        let at = 1 << 20;
        assert!(try_lock(&a, at + 5).unwrap() && try_lock(&a, at + 6).unwrap());
        for _ in 0..3 {
            // Ours do not count for us, but for the other one.
            assert!(!any_locked(&a, at, at + 10) && !is_locked(&a, at + 5));
            assert!(any_locked(&b, at, at + 10) && is_locked(&b, at + 5) && !is_locked(&b, at + 7));
            assert!(!try_lock(&b, at + 5).unwrap());
        }
        assert!(try_lock(&b, at + 9).unwrap() && any_locked(&a, at, at + 10));
        unlock(&a, at + 5).unwrap();
        assert!(try_lock(&b, at + 5).unwrap() && is_locked(&b, at + 6));
        drop(a);
        until("the lock goes with its file", || !is_locked(&b, at + 6));
        drop(b);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_file_that_is_replaced_keeps_its_path() {
        let dir = lab("path");
        let (file, link) = (dir.join("file"), dir.join("link"));
        std::fs::write(&file, "0").unwrap();
        std::os::windows::fs::symlink_file("file", &link).unwrap();
        let want = std::fs::canonicalize(&dir).unwrap().join("file");
        let done = Arc::new(AtomicBool::new(false));
        let writer = {
            let (dir, file, done) = (dir.clone(), file.clone(), done.clone());
            std::thread::spawn(move || {
                for n in 0..500 {
                    replace(&dir.join("new"), &file, &n.to_string(), access(&file)).unwrap();
                }
                done.store(true, Ordering::Relaxed);
            })
        };
        while !done.load(Ordering::Relaxed) {
            assert_eq!([real_path(&file).unwrap(), real_path(&link).unwrap()], [want.clone(), want.clone()]);
        }
        writer.join().unwrap();
        assert_eq!(real_path(&dir.join("none")).unwrap(), want.with_file_name("none"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Two that only look must never make a free lock look taken.
    #[test]
    fn a_free_lock_can_be_taken_while_others_look() {
        let dir = lab("look");
        let path = dir.join("f");
        let me = open_shared(&path).unwrap();
        let stop = Arc::new(AtomicU32::new(0));
        let all: Vec<_> = (0..2)
            .map(|_| {
                let (f, stop) = (open_to_look(&path).unwrap(), stop.clone());
                std::thread::spawn(move || {
                    while stop.load(Ordering::Relaxed) == 0 {
                        is_locked(&f, 1 << 20);
                    }
                })
            })
            .collect();
        let missed = (0..5000)
            .filter(|_| {
                let got = try_lock(&me, 1 << 20).unwrap();
                unlock(&me, 1 << 20).unwrap();
                !got
            })
            .count();
        stop.store(1, Ordering::Relaxed);
        all.into_iter().for_each(|t| t.join().unwrap());
        drop(me);
        std::fs::remove_dir_all(dir).unwrap();
        assert!(missed <= 5, "{missed} of 5000");
    }

    #[test]
    fn the_job_server_counts_and_catches() {
        let dir = lab("jobs");
        let mut jobs = JobServer::new(&dir, 3).unwrap();
        assert!(!jobs.take() && jobs.unread() == 0);
        assert!(jobs.put() && jobs.put());
        assert_eq!((jobs.unread(), offered(&dir, 3), offered(&dir, 4)), (2, 2, 0));
        assert!(jobs.take() && jobs.take() && !jobs.take());
        jobs.catch(2);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(jobs.caught(), 0);
        jobs.put();
        until("one is caught", || jobs.caught() == 1);
        assert_eq!(jobs.unread(), 0);
        remove_job_server(&dir, 3);
        assert_eq!(offered(&dir, 3), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
