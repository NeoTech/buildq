//! What all builds do now, for `--status` and `top`. Looks only: takes no lock
//! and no thread, and changes nothing.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::brake::{self, Limits, Pressure, Thermometer};
use crate::config::Config;
use crate::idle::{too_few, Idle, Meter};
use crate::run::{self, available_memory};
use crate::state::{Phase, Shared};
use crate::sys::{self, Process};

#[derive(Clone, Debug, Default)]
pub struct Build {
    pub pid: i32,
    pub running: bool,
    pub first: bool,
    pub stopped: bool,
    pub braked: bool,
    /// Braked because a drive is too hot.
    pub hot: bool,
    /// Stands still: more builds run than `max_runs`.
    pub frozen: bool,
    /// Size of the pool as the build knows it; 0 if it does not say.
    pub pool: usize,
    /// It keeps old values, because the config file has a mistake.
    pub faulty: bool,
    /// Has more threads, or could have more, than it uses. Not counted here.
    pub threads: usize,
    /// Seconds in the present phase.
    pub age: u64,
    pub key: String,
    pub folder: String,
    pub command: String,
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    /// In the order of the start, then in the order of the queue.
    pub builds: Vec<Build>,
    pub threads: usize,
    pub free: Option<u64>,
    /// Disk and memory.
    pub pressure: [Option<Pressure>; 2],
    /// Of the hottest drive, in degrees Celsius.
    pub temperature: Option<f64>,
    /// The load averages of 1, 5 and 15 minutes.
    pub load: Option<[f64; 3]>,
    /// Processors that have nothing to do, and how many a new build needs, if that
    /// is more.
    pub idle: Option<f64>,
    pub too_few: Option<(f64, usize)>,
}

/// What needs more than one look to give a value.
#[derive(Default)]
pub struct Meters {
    drives: Thermometer,
    pub processors: Meter,
}

impl Snapshot {
    /// Is the brake for a hot drive on? Also when no build runs that could say so.
    pub fn too_hot(&self, limits: Option<Limits>) -> bool {
        limits.is_some_and(|l| {
            self.temperature.is_some_and(|t| t >= l.high) || self.builds.iter().any(|b| b.running && b.hot)
        })
    }
}

pub fn take(cfg: &Config, meters: &mut Meters) -> Snapshot {
    let shared = Shared::look(&cfg.dir);
    let mut all = shared.as_ref().map(|s| s.others(None)).unwrap_or_default();
    all.sort_by_key(|(_, r)| (r.phase == Phase::Waiting, r.phase == Phase::Waiting && !r.first, r.seq));
    let mut unused = 0;
    let now = sys::now_ms();
    let mut builds = Vec::new();
    for (slot, r) in &all {
        let Some(shared) = &shared else { break };
        let running = r.phase == Phase::Running;
        // What its job server offers are threads that the build may use but does not.
        let spare = sys::offered(&shared.dir, *slot).min(usize::from(r.held).saturating_sub(1));
        unused += spare;
        let (command, key) = shared.command_and_key(*slot);
        builds.push(Build {
            pid: r.pid,
            running,
            first: r.first,
            stopped: sys::is_stopped(r.pid),
            braked: r.braked,
            hot: r.hot,
            frozen: r.frozen,
            pool: usize::from(r.threads),
            faulty: r.faulty,
            threads: usize::from(r.held) - spare,
            age: now.saturating_sub(r.since) / 1000,
            key: clean(&key),
            folder: sys::folder_of(r.pid).map(|p| clean(&p.to_string_lossy())).unwrap_or_default(),
            command: clean(&command),
        });
    }
    let taken = shared.as_ref().map_or(0, |s| s.tokens_taken(cfg.threads));
    let idle = meters.processors.look(cfg);
    let young = builds.iter().filter(|b| b.running && run::is_young(b.age.saturating_mul(1000))).count();
    let runs = builds.iter().any(|b| b.running);
    Snapshot {
        idle: match idle {
            Idle::Processors(n) => Some(n),
            _ => None,
        },
        too_few: too_few(idle, cfg.min_free_processors, young).filter(|_| runs),
        builds,
        threads: taken.saturating_sub(unused),
        free: available_memory(cfg),
        pressure: brake::read(cfg.pressure_dir.as_deref()),
        temperature: meters.drives.read(cfg.sensor_dir.as_deref(), now),
        load: run::load(cfg),
    }
}

/// Text from somewhere else, safe to show: no escape sequences, no control
/// characters, nothing that turns the direction of the text around.
pub fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.next() {
                // ESC [ parameters, one final letter
                Some('[') => while chars.next().is_some_and(|c| !('@'..='~').contains(&c)) {},
                // ESC ] (and P, X, ^, _) text, until BEL or ESC \
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    while let Some(c) = chars.next() {
                        if c == '\x07' || c == '\u{9c}' {
                            break;
                        }
                        if c == '\x1b' {
                            chars.next_if_eq(&'\\');
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\t' | '\n' | '\r' => out.push(' '),
            '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}' => {}
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Compilers and linkers that run now.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Steps {
    pub compiling: usize,
    pub linking: usize,
}

fn is_linker(name: &str) -> bool {
    matches!(name, "ld" | "lld" | "ld.lld" | "rust-lld" | "ld.bfd" | "ld.gold" | "mold" | "ld.mold" | "wild")
}

/// With sccache the compiler runs elsewhere; its client stands for it.
fn is_compiler(name: &str) -> bool {
    matches!(
        name,
        "rustc" | "clippy-driver" | "rustdoc" | "sccache" | "ccache" | "cc1" | "cc1plus" | "clang" | "clang++"
    )
}

/// Count the steps below each of `roots`, with one look at the processes.
pub fn steps(all: &[Process], roots: &[i32]) -> Vec<Steps> {
    let mut found = vec![Steps::default(); roots.len()];
    let by_pid: std::collections::HashMap<i32, &Process> = all.iter().map(|s| (s.pid, s)).collect();
    // The processes above, up to the build; empty if it belongs to no build.
    let above = |s: &Process| {
        let mut path = Vec::new();
        let mut at = s.ppid;
        while path.len() < 200 {
            if let Some(i) = roots.iter().position(|r| *r == at) {
                return Some((i, path));
            }
            path.push(at);
            at = by_pid.get(&at)?.ppid;
        }
        None
    };
    // A compiler that waits for its linker does not compile.
    let mut waits = std::collections::HashSet::new();
    let mut compilers = Vec::new();
    for s in all {
        let (link, compile) = (is_linker(&s.name), is_compiler(&s.name));
        if !link && !compile {
            continue;
        }
        let Some((i, path)) = above(s) else { continue };
        // One step can be several processes (sccache, rustc; ld, ld.lld).
        let inner =
            path.iter().filter_map(|p| by_pid.get(p)).any(
                |p| {
                    if link {
                        is_linker(&p.name)
                    } else {
                        is_compiler(&p.name)
                    }
                },
            );
        if link {
            waits.extend(path);
        }
        if inner {
            continue;
        }
        if link {
            if let Some(f) = found.get_mut(i) {
                f.linking += 1;
            }
        } else {
            compilers.push((s.pid, i));
        }
    }
    for (pid, i) in compilers {
        if let Some(f) = found.get_mut(i).filter(|_| !waits.contains(&pid)) {
            f.compiling += 1;
        }
    }
    found
}

/// A line of the run log.
#[derive(Clone, Debug, PartialEq)]
pub struct Finished {
    /// When it ended, as in the log (UTC).
    pub at: String,
    pub waited: f64,
    pub ran: f64,
    pub exit: i32,
    pub key: String,
    pub folder: String,
    pub command: String,
}

/// The last builds in the run log, the newest first.
pub fn finished(log: &Path, most: usize) -> Vec<Finished> {
    // The end of the file is enough.
    const TAIL: u64 = 64 << 10;
    let mut bytes = Vec::new();
    let read = File::open(log).and_then(|mut f| {
        let len = f.metadata()?.len();
        f.seek(SeekFrom::Start(len.saturating_sub(TAIL)))?;
        f.take(TAIL).read_to_end(&mut bytes)
    });
    if read.is_err() {
        return Vec::new();
    }
    String::from_utf8_lossy(&bytes).lines().rev().filter_map(parse).take(most).collect()
}

fn parse(line: &str) -> Option<Finished> {
    let mut f = line.split('\t').peekable();
    let at = f.next().filter(|t| t.len() == 20 && t.ends_with('Z'))?;
    Some(Finished {
        at: clean(at),
        waited: f.next()?.strip_prefix("wait=")?.parse().ok()?,
        ran: f.next()?.strip_prefix("run=")?.parse().ok()?,
        exit: f.next()?.strip_prefix("exit=")?.parse().ok()?,
        key: clean(f.next()?.strip_prefix("key=")?),
        // Older logs have no folder.
        folder: f
            .next_if(|v| v.starts_with("dir="))
            .and_then(|v| v.strip_prefix("dir="))
            .map(clean)
            .unwrap_or_default(),
        command: clean(f.next()?),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn no_escape_gets_through() {
        for (dirty, want) in [
            ("a\x1b[31;1mred\x1b[0m b", "ared b"),
            ("x\x1b]0;title\x07y\x1b]52;c;AAAA\x1b\\z", "xyz"),
            ("\x1bcreset\x1b", "reset"),
            ("tab\tline\nbell\x07 c1\u{9b}31m", "tab line bell c131m"),
            ("rtl\u{202e}evil", "rtlevil"),
            ("plain é 漢", "plain é 漢"),
        ] {
            assert_eq!(clean(dirty), want);
        }
    }

    #[test]
    fn counts_steps_not_processes() {
        let p = |pid, ppid, name: &str| Process { pid, ppid, name: name.into() };
        let all = [
            p(10, 1, "buildq"),
            p(11, 10, "cargo"),
            p(12, 11, "rustc"),
            p(13, 11, "rustc"),
            p(14, 13, "cc"),
            p(15, 14, "collect2"),
            p(16, 15, "ld"),
            p(17, 11, "sccache"),
            p(18, 17, "rustc"),
            p(20, 1, "buildq"),
            p(21, 20, "ld"),
            p(30, 1, "rustc"),
        ];
        let s = steps(&all, &[10, 20]);
        assert_eq!(s, [Steps { compiling: 2, linking: 1 }, Steps { compiling: 0, linking: 1 }]);
    }

    #[test]
    fn reads_new_and_old_log_lines() {
        let new = "2030-01-02T03:04:05Z\twait=1.5\trun=60.0\texit=101\tkey=k\tdir=/a b\tcargo test";
        let f = parse(new).unwrap();
        assert_eq!((f.exit, f.key.as_str(), f.folder.as_str(), f.command.as_str()), (101, "k", "/a b", "cargo test"));
        let old = "2030-01-02T03:04:05Z\twait=1.5\trun=60.0\texit=0\tkey=-\tcargo test";
        assert_eq!(parse(old).unwrap().folder, "");
        for bad in ["", "x", "2030-01-02T03:04:05Z\twait=1", "half a line\trun=2"] {
            assert_eq!(parse(bad), None);
        }
    }
}
