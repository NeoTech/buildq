//! Everything that depends on the operating system. All `unsafe` code of the
//! program is below this folder, and so is each `cfg` for a system.
//!
//! The other files see only the names that are exported here. None of them has a
//! descriptor, a signal or the path of a pipe in it, so that a system without
//! these things can offer the same names.
//!
//! - `unix.rs`: what Linux and macOS have in common.
//! - `linux.rs`, `macos.rs`: the rest, with the same names in both.
//! - `windows.rs`: all of it for Windows.

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod os;
#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod os;
#[cfg(windows)]
#[path = "windows.rs"]
mod os;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix;

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
compile_error!("buildq works on Linux, macOS and Windows only");

pub use os::*;
#[cfg(not(windows))]
pub use unix::*;

/// How a build ended.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Exit(How);

#[derive(Clone, Copy, Debug, PartialEq)]
enum How {
    Code(i32),
    #[cfg_attr(windows, allow(dead_code))]
    Signal(i32),
}

impl Exit {
    pub fn with(code: i32) -> Exit {
        Exit(How::Code(code))
    }

    /// The signal that ended it, or that asks it to end.
    #[cfg(feature = "cluster")]
    pub fn signal(self) -> Option<i32> {
        match self.0 {
            How::Code(_) => None,
            How::Signal(s) => Some(s),
        }
    }

    /// As a shell shows it: 128 and the number of the signal, if one ended it.
    pub fn code(self) -> i32 {
        match self.0 {
            How::Code(c) => c,
            How::Signal(s) => 128 + s,
        }
    }
}

/// A process, for the count of compilers and linkers.
pub struct Process {
    pub pid: i32,
    pub ppid: i32,
    pub name: String,
}

/// The limits for one build. Bytes; None means no limit.
#[derive(Clone, Copy)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct Bounds {
    pub cpu_weight: u32,
    pub memory_high: Option<u64>,
    pub memory_max: Option<u64>,
    pub swap_max: Option<u64>,
}

/// What became of the start of a command.
pub enum Started {
    Running,
    Failed(std::io::Error),
}

/// The number behind `name` in a text like /proc/meminfo, in bytes.
pub fn memory_line(text: &str, name: &str) -> Option<u64> {
    let rest = text.lines().find_map(|l| l.strip_prefix(name))?;
    rest.split_whitespace().next()?.parse::<u64>().ok()?.checked_mul(1024)
}

/// The averages of 1, 5 and 15 minutes in a text like /proc/loadavg.
pub fn load_line(text: &str) -> Option<[f64; 3]> {
    let mut words = text.split_whitespace().map(|w| w.parse::<f64>().ok().filter(|l| l.is_finite() && *l >= 0.0));
    Some([words.next()??, words.next()??, words.next()??])
}

/// Time of all processors together since the machine started, in any unit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProcessorTimes {
    pub processors: usize,
    pub all: u64,
    pub idle: u64,
}

/// The same from a text like /proc/stat.
pub fn processor_lines(text: &str) -> Option<ProcessorTimes> {
    let first = text.lines().next()?.strip_prefix("cpu ")?;
    // user nice system idle iowait irq softirq steal; the two behind them are
    // already a part of user and nice.
    let times = first.split_whitespace().take(8).map(|w| w.parse::<u64>().ok()).collect::<Option<Vec<_>>>()?;
    // A processor whose program waits for the disk can do something else.
    let idle = times.get(3)?.checked_add(*times.get(4)?)?;
    let all = times.iter().try_fold(0u64, |sum, t| sum.checked_add(*t))?;
    let processors = text.lines().skip(1).take_while(|l| l.starts_with("cpu")).count();
    (processors > 0).then_some(ProcessorTimes { processors, all, idle })
}

/// Lets a whole build stand still. Only Linux can, with a scope.
#[cfg(not(target_os = "linux"))]
pub struct Freezer(std::convert::Infallible);

#[cfg(not(target_os = "linux"))]
impl Freezer {
    #[cfg(target_os = "macos")]
    fn of(_pid: i32) -> Option<Freezer> {
        None
    }

    pub fn freeze(&self, _on: bool) -> std::io::Result<()> {
        match self.0 {}
    }

    pub fn is_frozen(&self) -> bool {
        match self.0 {}
    }

    pub fn holds_up_others(&self) -> bool {
        match self.0 {}
    }
}

/// Exit codes for a command that did not start, the same as those of `env`.
fn code_for(e: &std::io::Error) -> i32 {
    if e.kind() == std::io::ErrorKind::NotFound {
        127
    } else {
        126
    }
}
