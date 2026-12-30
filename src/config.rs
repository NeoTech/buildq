//! Settings: built-in defaults, then the config file, then the environment.

use std::path::{Path, PathBuf};

use crate::brake::Limits;
use crate::sys;

/// Most pool threads that the state file has room for.
pub const MAX_THREADS: usize = 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// Size of the shared pool: how many build steps run at once, all builds together.
    pub threads: usize,
    /// The most threads for one build while others run or wait.
    pub per_run: usize,
    /// For the disk and for the memory. None: no brake for it.
    pub pressure: [Option<Limits>; 2],
    /// Degrees Celsius of the hottest drive. None: no brake for it.
    pub disk_temp: Option<Limits>,
    /// No new build starts.
    pub paused: bool,
    /// A folder with the files `io` and `memory`, for tests. None: ask the system.
    pub pressure_dir: Option<PathBuf>,
    /// A folder with sensors, for tests. None: ask the system.
    pub sensor_dir: Option<PathBuf>,
    /// How many builds run at once. Never more than `threads`.
    pub max_runs: usize,
    /// A new build starts only when this many bytes are available.
    pub min_free: u64,
    /// A second build starts only when the load average of the last minute is not
    /// above this. None: no limit.
    pub max_load: Option<f64>,
    /// A second build starts only when this many processors have nothing to do.
    /// None: no limit.
    pub min_free_processors: Option<usize>,
    /// After this many minutes in the queue a build counts as one with `--first`. None: never.
    pub first_after: Option<f64>,
    /// How many processors one build sees. None: all of them.
    pub processors_per_run: Option<usize>,
    /// Put each build in its own systemd scope.
    pub scope: bool,
    pub cpu_weight: u32,
    /// Bytes; None means no limit.
    pub memory_high: Option<u64>,
    pub memory_max: Option<u64>,
    pub swap_max: Option<u64>,
    /// Also offer the pool through MAKEFLAGS (make 4.4 or later, ninja 1.13 or later).
    pub makeflags: bool,
    pub dir: PathBuf,
    /// None: no log.
    pub log: Option<PathBuf>,
    /// The image for `--box`. None: no box.
    pub box_image: Option<String>,
    /// The files of the boxes.
    pub box_dir: PathBuf,
    /// `docker`, or a program with the same options.
    pub box_program: String,
    /// More options for `docker run`, split at spaces.
    pub box_args: String,
    /// None: code of everybody runs without a box.
    pub guard: Option<Guard>,
    /// For builds on other machines. Does nothing without the secret of a cluster.
    pub cluster: Cluster,
    /// A shell command whose output `buildq top` shows.
    pub top_command: Option<String>,
    /// Show only the lines that begin with this.
    pub top_filter: String,
    /// A file with memory numbers, for tests. None: ask the system.
    pub meminfo: Option<PathBuf>,
    /// A file like /proc/stat, for tests. None: ask the system.
    pub procstat: Option<PathBuf>,
    /// A file like /proc/loadavg, for tests. None: ask the system.
    pub loadavg: Option<PathBuf>,
    /// The config file, if there is a place for one.
    pub file: Option<PathBuf>,
    /// `max_threads_per_run` and `max_runs` as written, before they are fitted.
    pub written: [Option<usize>; 2],
    /// What is odd in the file but no reason to stop.
    pub notes: Vec<String>,
}

/// The settings of the cluster (see CLUSTER.md).
#[derive(Debug, Clone, PartialEq)]
pub struct Cluster {
    /// For the announcements (UDP) and, if it is free, for the builds (TCP).
    pub port: u16,
    /// Machines that are asked directly: `host` or `host:port`.
    pub peers: Vec<String>,
    /// How many builds of other machines run here at once. None: `max_runs`.
    pub guests: Option<usize>,
    /// What this machine has that a project can ask for.
    pub labels: Vec<String>,
    /// How the other machines call this one. Empty: the name of the host.
    pub name: String,
    /// Where the announcements go.
    pub broadcast: String,
    /// The address on which this machine listens.
    pub bind: String,
    /// The copies of the trees of other machines.
    pub dir: PathBuf,
    /// A copy that nobody used for so many days is removed.
    pub keep_days: u64,
    /// No guest is taken with fewer free bytes on the disk of `dir`.
    pub min_free_disk: u64,
    /// More variables that may go to the other machine with a build.
    pub env: Vec<String>,
}

/// Whose code may run outside a box.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Guard {
    /// Names, and addresses with an `@`.
    pub trusted: Vec<String>,
    /// Full names of branches whose commits are all trusted.
    pub base: Vec<String>,
    /// Commits that the owner has read, with all that is before them.
    pub allow: Vec<String>,
}

/// Settings that no variable can change: a build must not switch off its guard
/// on the way. A line adds to the lines before it.
const GUARD_KEYS: [(&str, &str); 3] = [
    ("guard_trusted", "BUILDQ_GUARD_TRUSTED"),
    ("guard_base", "BUILDQ_GUARD_BASE"),
    ("guard_allow", "BUILDQ_GUARD_ALLOW"),
];

/// Every other setting: name in the config file, name in the environment.
const KEYS: &[(&str, &str)] = &[
    ("threads", "BUILDQ_THREADS"),
    ("max_threads_per_run", "BUILDQ_MAX_THREADS_PER_RUN"),
    ("pressure_high", "BUILDQ_PRESSURE_HIGH"),
    ("pressure_low", "BUILDQ_PRESSURE_LOW"),
    ("disk_pressure_high", "BUILDQ_DISK_PRESSURE_HIGH"),
    ("disk_pressure_low", "BUILDQ_DISK_PRESSURE_LOW"),
    ("memory_pressure_high", "BUILDQ_MEMORY_PRESSURE_HIGH"),
    ("memory_pressure_low", "BUILDQ_MEMORY_PRESSURE_LOW"),
    ("disk_temp_high", "BUILDQ_DISK_TEMP_HIGH"),
    ("disk_temp_low", "BUILDQ_DISK_TEMP_LOW"),
    ("paused", "BUILDQ_PAUSED"),
    ("pressure_dir", "BUILDQ_PRESSURE_DIR"),
    ("sensor_dir", "BUILDQ_SENSOR_DIR"),
    ("max_runs", "BUILDQ_MAX_RUNS"),
    ("min_free_memory", "BUILDQ_MIN_FREE_MEMORY"),
    ("max_load", "BUILDQ_MAX_LOAD"),
    ("min_free_processors", "BUILDQ_MIN_FREE_PROCESSORS"),
    ("first_after", "BUILDQ_FIRST_AFTER"),
    ("processors_per_run", "BUILDQ_PROCESSORS_PER_RUN"),
    ("scope", "BUILDQ_SCOPE"),
    ("cpu_weight", "BUILDQ_CPU_WEIGHT"),
    ("memory_high", "BUILDQ_MEMORY_HIGH"),
    ("memory_max", "BUILDQ_MEMORY_MAX"),
    ("swap_max", "BUILDQ_SWAP_MAX"),
    ("makeflags", "BUILDQ_MAKEFLAGS"),
    ("dir", "BUILDQ_DIR"),
    ("log", "BUILDQ_LOG"),
    ("box_image", "BUILDQ_BOX_IMAGE"),
    ("box_dir", "BUILDQ_BOX_DIR"),
    ("box_program", "BUILDQ_BOX_PROGRAM"),
    ("box_args", "BUILDQ_BOX_ARGS"),
    ("cluster_port", "BUILDQ_CLUSTER_PORT"),
    ("cluster_peers", "BUILDQ_CLUSTER_PEERS"),
    ("cluster_guests", "BUILDQ_CLUSTER_GUESTS"),
    ("cluster_labels", "BUILDQ_CLUSTER_LABELS"),
    ("cluster_name", "BUILDQ_CLUSTER_NAME"),
    ("cluster_broadcast", "BUILDQ_CLUSTER_BROADCAST"),
    ("cluster_bind", "BUILDQ_CLUSTER_BIND"),
    ("cluster_dir", "BUILDQ_CLUSTER_DIR"),
    ("cluster_keep_days", "BUILDQ_CLUSTER_KEEP_DAYS"),
    ("cluster_min_free_disk", "BUILDQ_CLUSTER_MIN_FREE_DISK"),
    ("cluster_env", "BUILDQ_CLUSTER_ENV"),
    ("top_command", "BUILDQ_TOP_COMMAND"),
    ("top_filter", "BUILDQ_TOP_FILTER"),
    ("meminfo", "BUILDQ_MEMINFO"),
    ("loadavg", "BUILDQ_LOADAVG"),
    ("procstat", "BUILDQ_PROCSTAT"),
];

/// What the machine looks like; separate so that tests can choose it.
pub struct Machine {
    pub processors: usize,
    pub memory: u64,
}

impl Machine {
    pub fn here() -> Machine {
        // All processors, also those that this process may not use (taskset):
        // every build must find the same size of the pool.
        Machine { processors: sys::processors(), memory: sys::total_memory().unwrap_or(0) }
    }
}

type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

pub fn environment(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// The variable that fixes this setting, if one is set.
pub fn fixed_by(env: Env, key: &str) -> Option<&'static str> {
    let general = match key {
        "disk_pressure_high" | "memory_pressure_high" => "pressure_high",
        "disk_pressure_low" | "memory_pressure_low" => "pressure_low",
        _ => key,
    };
    KEYS.iter()
        .filter(|(k, _)| *k == key || *k == general)
        .map(|(_, var)| *var)
        .find(|var| env(var).is_some_and(|v| !v.is_empty()))
}

/// The name and the value of a line. None for an empty line or a comment.
pub fn split_line(line: &str) -> Option<Result<(&str, &str), String>> {
    let mut line = line.trim();
    // In quotes a # is a normal character.
    let quoted = line.split_once('=').is_some_and(|(k, v)| !k.contains('#') && v.trim().starts_with('"'));
    if quoted {
        line = line.rfind('"').and_then(|end| line.get(..=end)).unwrap_or(line);
    } else {
        line = line.split('#').next().unwrap_or("").trim();
    }
    if line.is_empty() {
        return None;
    }
    Some(match line.split_once('=') {
        None => Err("expected `name = value`".into()),
        Some((k, v)) => {
            let v = v.trim();
            Ok((k.trim(), v.strip_prefix('"').and_then(|v| v.strip_suffix('"')).unwrap_or(v)))
        }
    })
}

/// What `disk_temp_high` and `disk_temp_low` may be, in degrees Celsius.
pub const TEMPERATURES: std::ops::RangeInclusive<f64> = 20.0..=110.0;

/// What `max_load` may be.
pub const LOADS: std::ops::RangeInclusive<f64> = 1.0..=100_000.0;
/// Of `first_after`; the longest is a week.
pub const MINUTES: std::ops::RangeInclusive<f64> = 0.01..=10080.0;

/// High and low, for the pressure of the disk and of the memory, and for the
/// temperature; None is `off`.
struct Marks {
    pressure: [[Option<f64>; 2]; 2],
    heat: [Option<f64>; 2],
}

impl Config {
    /// For a view, which must also work when the file has a mistake: leaves the
    /// faulty lines out and says what is wrong.
    pub fn load_anyway(env: Env, machine: &Machine) -> Result<(Config, Option<String>), String> {
        let error = match Self::load(env, machine) {
            Ok(c) => return Ok((c, None)),
            Err(e) => e,
        };
        let (path, text) = Self::read(env).unwrap_or_else(|_| (Self::path(env), String::new()));
        let home = sys::home(env);
        let mut good = String::new();
        for line in text.lines() {
            let with = format!("{good}{line}\n");
            if Self::build(&with, path.clone(), env, machine, home.as_deref()).is_ok() {
                good = with;
            }
        }
        Self::build(&good, path, env, machine, home.as_deref()).map(|c| (c, Some(error)))
    }

    pub fn load(env: Env, machine: &Machine) -> Result<Config, String> {
        let (path, text) = Self::read(env)?;
        let home = sys::home(env);
        Self::build(&text, path, env, machine, home.as_deref())
    }

    fn path(env: Env) -> Option<PathBuf> {
        let given = env("BUILDQ_CONFIG").filter(|v| !v.is_empty()).map(PathBuf::from);
        given.or_else(|| Some(sys::config_home(env)?.join("buildq").join("config")))
    }

    fn read(env: Env) -> Result<(Option<PathBuf>, String), String> {
        let given = env("BUILDQ_CONFIG").is_some_and(|v| !v.is_empty());
        let path = Self::path(env);
        let text = match path.as_ref().map(|p| sys::patient(|| std::fs::read_to_string(p))) {
            None => String::new(),
            Some(Ok(t)) => t,
            Some(Err(e)) if e.kind() == std::io::ErrorKind::NotFound && !given => String::new(),
            Some(Err(e)) => {
                let name = path.unwrap_or_default();
                return Err(format!("cannot read {}: {e}", name.display()));
            }
        };
        Ok((path, text))
    }

    pub fn build(
        text: &str,
        file: Option<PathBuf>,
        env: Env,
        machine: &Machine,
        home: Option<&Path>,
    ) -> Result<Config, String> {
        let processors = machine.processors.clamp(1, MAX_THREADS);
        let dir = sys::state_folder(home).unwrap_or_default();
        let log = sys::log_home(env, home).map(|d| d.join("buildq").join("runs.log"));
        let mut c = Config {
            threads: processors,
            per_run: 0,
            pressure: [None; 2],
            disk_temp: None,
            paused: false,
            pressure_dir: None,
            sensor_dir: None,
            max_runs: 0,
            min_free: machine.memory / 10,
            // Up to here the work still goes on well; far above it, everything is slow.
            max_load: Some(machine.processors.max(1) as f64 * 2.0),
            min_free_processors: Some(0),
            first_after: Some(60.0),
            processors_per_run: None,
            scope: true,
            cpu_weight: 50,
            memory_high: Some(machine.memory / 10 * 6),
            memory_max: Some(machine.memory / 10 * 7),
            swap_max: None,
            makeflags: false,
            dir,
            log,
            box_image: None,
            box_dir: sys::cache_home(env, home).unwrap_or_default().join("buildq").join("box"),
            box_program: "docker".into(),
            box_args: String::new(),
            guard: None,
            cluster: Cluster {
                port: 47110,
                peers: Vec::new(),
                guests: None,
                labels: Vec::new(),
                name: String::new(),
                broadcast: "255.255.255.255".into(),
                bind: "0.0.0.0".into(),
                dir: sys::cache_home(env, home).unwrap_or_default().join("buildq").join("cluster"),
                keep_days: 14,
                min_free_disk: 10 << 30,
                env: Vec::new(),
            },
            top_command: None,
            top_filter: String::new(),
            meminfo: None,
            loadavg: None,
            procstat: None,
            file,
            written: [None; 2],
            notes: Vec::new(),
        };
        let name = c.file.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
        let mut lines = Vec::new();
        for (i, line) in text.lines().enumerate() {
            if let Some(pair) = split_line(line) {
                let at = format!("{name}, line {}", i + 1);
                lines.push((at.clone(), pair.map_err(|e| format!("{at}: {e}"))?));
            }
        }
        let vars: Vec<(String, (&str, String))> = KEYS
            .iter()
            .filter_map(|(key, var)| {
                let v = env(var).filter(|v| !v.is_empty())?;
                Some((var.to_string(), (*key, v.trim().to_string())))
            })
            .collect();
        let vars = vars.iter().map(|(at, (k, v))| (at.clone(), (*k, v.as_str()))).collect();
        let mut marks = Marks { pressure: [[Some(20.0), Some(5.0)]; 2], heat: [Some(75.0), Some(68.0)] };
        for (key, var) in GUARD_KEYS {
            if env(var).is_some() {
                c.notes.push(format!("{var} does nothing: {key} counts only in the config file"));
            }
        }
        let (mut guard, mut guard_off) = (Guard::default(), false);
        for source in [lines, vars] {
            // The names for both kinds of pressure first: the exact ones win.
            let (both, rest): (Vec<_>, Vec<_>) =
                source.into_iter().partition(|(_, (k, _))| matches!(*k, "pressure_high" | "pressure_low"));
            for (at, (k, v)) in both.into_iter().chain(rest) {
                if k.starts_with("guard") {
                    // Also a wrong name: with only a note, the guard would be off.
                    guard.add(k, v, &mut guard_off).map_err(|e| format!("{at}: {k}: {e}"))?;
                    continue;
                }
                if !KEYS.iter().any(|(known, _)| *known == k) {
                    c.notes.push(format!("{at}: unknown setting `{}`", crate::snapshot::clean(k)));
                    continue;
                }
                c.set(k, v, machine, &mut marks).map_err(|e| format!("{at}: {k}: {e}"))?;
                if let Some(why) = sys::no_effect(k).filter(|_| v != "off") {
                    c.notes.push(format!("{at}: {k} does nothing here: {why}"));
                }
            }
        }
        for ((limits, marks), what) in c.pressure.iter_mut().zip(marks.pressure).zip(["disk", "memory"]) {
            *limits = match marks {
                [None, _] => None,
                [Some(high), Some(low)] if low <= high => Some(Limits { high, low }),
                _ => {
                    let name = format!("{what}_pressure");
                    return Err(format!("{name}_low must be a number and not above {name}_high"));
                }
            };
        }
        c.disk_temp = match marks.heat {
            [None, _] => None,
            [Some(high), Some(low)] if low < high => Some(Limits { high, low }),
            [Some(high), Some(low)] => {
                return Err(format!("disk_temp_low ({low}) must be below disk_temp_high ({high})"));
            }
            _ => return Err("disk_temp_low must be a number; for no brake, set disk_temp_high to off".into()),
        };
        if guard.trusted.is_empty() && !guard_off && guard != Guard::default() {
            return Err("guard_base and guard_allow need guard_trusted: who is trusted?".into());
        }
        c.guard = (!guard_off && !guard.trusted.is_empty()).then_some(guard);
        c.written = [c.per_run, c.max_runs].map(|n| (n > 0).then_some(n));
        if c.per_run == 0 {
            // Three builds fill the pool, and one alone cannot flood the disk.
            c.per_run = c.threads.div_ceil(3).max(2);
        }
        c.per_run = c.per_run.min(c.threads);
        c.min_free_processors = c.min_free_processors.map(|n| match n {
            // Half of what one build takes: the builds that run give threads back
            // to a new one, but test programs and containers do not.
            0 => c.per_run.div_ceil(2),
            n => n.min(processors),
        });
        if c.max_runs == 0 {
            c.max_runs = (c.threads / 4).clamp(2, 8);
        }
        // Each running build owns at least one thread of the pool.
        c.max_runs = c.max_runs.min(c.threads);
        if c.dir.as_os_str().is_empty() {
            return Err("no place for the state files: set BUILDQ_DIR".into());
        }
        for dir in [&mut c.dir, &mut c.box_dir, &mut c.cluster.dir] {
            if dir.is_relative() {
                *dir = std::env::current_dir().map_err(|e| format!("cannot find the current folder: {e}"))?.join(&*dir);
            }
        }
        if sys::STATE_PATH_TRAVELS && c.dir.to_string_lossy().contains(char::is_whitespace) {
            // The path travels in CARGO_MAKEFLAGS, which is split at spaces.
            return Err(format!("the state folder must not have a space in its name: {}", c.dir.display()));
        }
        Ok(c)
    }

    fn set(&mut self, key: &str, v: &str, m: &Machine, marks: &mut Marks) -> Result<(), String> {
        match key {
            "threads" => self.threads = number(v, 1, MAX_THREADS)?,
            "max_threads_per_run" => self.per_run = number(v, 1, MAX_THREADS)?,
            "pressure_high" => {
                let v = percent(v)?;
                marks.pressure.iter_mut().for_each(|m| m[0] = v);
            }
            "pressure_low" => {
                let v = percent(v)?;
                marks.pressure.iter_mut().for_each(|m| m[1] = v);
            }
            "disk_pressure_high" => marks.pressure[0][0] = percent(v)?,
            "disk_pressure_low" => marks.pressure[0][1] = percent(v)?,
            "memory_pressure_high" => marks.pressure[1][0] = percent(v)?,
            "memory_pressure_low" => marks.pressure[1][1] = percent(v)?,
            "disk_temp_high" => marks.heat[0] = degrees(v)?,
            "disk_temp_low" => marks.heat[1] = degrees(v)?,
            "paused" => self.paused = switch(v)?,
            "pressure_dir" => self.pressure_dir = Some(PathBuf::from(v)),
            "sensor_dir" => self.sensor_dir = Some(PathBuf::from(v)),
            "max_runs" => self.max_runs = number(v, 1, MAX_THREADS)?,
            "min_free_memory" => self.min_free = size(v, m.memory)?.unwrap_or(0),
            "max_load" => self.max_load = load(v)?,
            "min_free_processors" => {
                self.min_free_processors = if v == "off" { None } else { Some(number(v, 1, MAX_THREADS)?) }
            }
            "first_after" => self.first_after = minutes(v)?,
            "processors_per_run" => {
                self.processors_per_run = if v == "off" { None } else { Some(number(v, 1, MAX_THREADS)?) }
            }
            "scope" => self.scope = switch(v)?,
            "cpu_weight" => self.cpu_weight = number(v, 1, 10000)? as u32,
            "memory_high" => self.memory_high = size(v, m.memory)?,
            "memory_max" => self.memory_max = size(v, m.memory)?,
            "swap_max" => self.swap_max = size(v, m.memory)?,
            "makeflags" => self.makeflags = switch(v)?,
            "dir" => self.dir = PathBuf::from(v),
            "log" => self.log = (v != "off").then(|| PathBuf::from(v)),
            "box_image" => self.box_image = (v != "off").then(|| v.into()),
            "box_dir" => self.box_dir = PathBuf::from(v),
            "box_program" => self.box_program = v.into(),
            "box_args" => self.box_args = v.into(),
            "cluster_port" => self.cluster.port = number(v, 1, 65535)? as u16,
            "cluster_peers" => self.cluster.peers = words(v)?,
            "cluster_guests" => self.cluster.guests = Some(number(v, 0, MAX_THREADS)?),
            "cluster_labels" => self.cluster.labels = words(v)?,
            "cluster_name" => self.cluster.name = word(v)?,
            "cluster_broadcast" => self.cluster.broadcast = word(v)?,
            "cluster_bind" => self.cluster.bind = word(v)?,
            "cluster_dir" => self.cluster.dir = PathBuf::from(v),
            "cluster_keep_days" => self.cluster.keep_days = number(v, 1, 3650)? as u64,
            "cluster_min_free_disk" => self.cluster.min_free_disk = size(v, 0)?.unwrap_or(0),
            "cluster_env" => self.cluster.env = words(v)?,
            "top_command" => self.top_command = (v != "off").then(|| v.into()),
            "top_filter" => self.top_filter = v.into(),
            "meminfo" => self.meminfo = Some(PathBuf::from(v)),
            "loadavg" => self.loadavg = Some(PathBuf::from(v)),
            "procstat" => self.procstat = Some(PathBuf::from(v)),
            _ => return Err(format!("unknown setting `{key}`")),
        }
        Ok(())
    }
}

impl Guard {
    fn add(&mut self, key: &str, v: &str, off: &mut bool) -> Result<(), String> {
        let list = match key {
            "guard_trusted" if v == "off" => {
                *off = true;
                return Ok(());
            }
            "guard_trusted" => &mut self.trusted,
            "guard_base" => &mut self.base,
            "guard_allow" => &mut self.allow,
            _ => return Err(format!("unknown; the guard has {}", GUARD_KEYS.map(|(k, _)| k).join(", "))),
        };
        for word in v.split(',').map(str::trim) {
            list.push(match key {
                _ if word.is_empty() => return Err("an empty name in the list".into()),
                "guard_trusted" if word.contains(['<', '>', '"']) => {
                    return Err(format!("`{word}`: write a name or an address, without < > and quotes"));
                }
                "guard_base" => branch(word)?,
                "guard_allow" if !crate::guard::is_id(word) => {
                    return Err(format!("`{word}` is not a full commit id (40 or 64 of 0-9 and a-f)"));
                }
                _ => word.to_string(),
            });
        }
        Ok(())
    }
}

/// The full name of a branch. A short name is one of another repository: a tag or a
/// local branch with the same name must not take its place.
fn branch(v: &str) -> Result<String, String> {
    let odd = |c: char| c.is_whitespace() || c.is_control() || "~^:?*[\\\"".contains(c);
    if v.contains(odd)
        || v.contains("..")
        || v.contains("@{")
        || v.split('/').any(|p| p.is_empty() || p.starts_with('-'))
    {
        return Err(format!("`{v}` is not the name of a branch"));
    }
    match v.split_once('/') {
        Some(("refs", _)) => Ok(v.into()),
        Some(_) => Ok(format!("refs/remotes/{v}")),
        None => Err(format!("`{v}`: write origin/{v}, or refs/heads/{v} for the branch of your own copy")),
    }
}

/// A name without spaces or signs that a terminal or a list would read as its own.
fn word(v: &str) -> Result<String, String> {
    let plain = |c: char| c.is_alphanumeric() || "-_.:/@+".contains(c);
    if v.is_empty() || v.chars().count() > 255 || !v.chars().all(plain) {
        return Err(format!("`{}` is not a plain name", crate::snapshot::clean(v)));
    }
    Ok(v.into())
}

/// Plain names with commas between them. Empty, or `off`: none.
fn words(v: &str) -> Result<Vec<String>, String> {
    if v.is_empty() || v == "off" {
        return Ok(Vec::new());
    }
    v.split(',').map(|w| word(w.trim())).collect()
}

fn number(v: &str, min: usize, max: usize) -> Result<usize, String> {
    match v.parse::<usize>() {
        Ok(n) if (min..=max).contains(&n) => Ok(n),
        _ => Err(format!("`{v}` is not a number from {min} to {max}")),
    }
}

fn percent(v: &str) -> Result<Option<f64>, String> {
    if v == "off" {
        return Ok(None);
    }
    match v.trim_end_matches('%').trim().parse::<f64>() {
        Ok(p) if (0.0..=100.0).contains(&p) => Ok(Some(p)),
        _ => Err(format!("`{v}` is not a percentage from 0 to 100, or off")),
    }
}

fn degrees(v: &str) -> Result<Option<f64>, String> {
    if v == "off" {
        return Ok(None);
    }
    match v.trim_end_matches(['C', 'c']).trim().parse::<f64>() {
        Ok(t) if TEMPERATURES.contains(&t) => Ok(Some(t)),
        _ => {
            Err(format!("`{v}` is not a temperature from {} to {} C, or off", TEMPERATURES.start(), TEMPERATURES.end()))
        }
    }
}

fn load(v: &str) -> Result<Option<f64>, String> {
    if v == "off" {
        return Ok(None);
    }
    match v.parse::<f64>() {
        Ok(l) if LOADS.contains(&l) => Ok(Some(l)),
        _ => Err(format!("`{v}` is not a load average from {} to {}, or off", LOADS.start(), LOADS.end())),
    }
}

fn minutes(v: &str) -> Result<Option<f64>, String> {
    if v == "off" {
        return Ok(None);
    }
    match v.parse::<f64>() {
        Ok(m) if MINUTES.contains(&m) => Ok(Some(m)),
        _ => Err(format!("`{v}` is not a number of minutes from {} to {}, or off", MINUTES.start(), MINUTES.end())),
    }
}

fn switch(v: &str) -> Result<bool, String> {
    match v {
        "on" | "true" | "yes" | "1" => Ok(true),
        "off" | "false" | "no" | "0" => Ok(false),
        _ => Err(format!("`{v}` is not `on` or `off`")),
    }
}

/// A number of bytes, as `8G` or `512M`.
#[cfg_attr(not(feature = "cluster"), allow(dead_code))]
pub fn bytes(v: &str) -> Result<u64, String> {
    size(v, 0)?.ok_or_else(|| "`off` is not a size".into())
}

/// `8G`, `512M`, `20%` (of the memory of the machine), plain bytes, or `off`.
fn size(v: &str, memory: u64) -> Result<Option<u64>, String> {
    let bad = || format!("`{v}` is not a size such as 8G, 512M, 20% or off");
    if v == "off" {
        return Ok(None);
    }
    if let Some(p) = v.strip_suffix('%') {
        return match p.trim().parse::<u64>() {
            Ok(p) if p <= 100 => Ok(Some((u128::from(memory) * u128::from(p) / 100) as u64)),
            _ => Err(bad()),
        };
    }
    let digits = v.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let unit: u64 = match v.get(digits.len()..).unwrap_or("").to_ascii_uppercase().as_str() {
        "" | "B" => 1,
        "K" | "KB" | "KIB" => 1 << 10,
        "M" | "MB" | "MIB" => 1 << 20,
        "G" | "GB" | "GIB" => 1 << 30,
        "T" | "TB" | "TIB" => 1 << 40,
        _ => return Err(bad()),
    };
    digits.trim().parse::<u64>().ok().and_then(|n| n.checked_mul(unit)).map(Some).ok_or_else(bad)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    const M: Machine = Machine { processors: 16, memory: 100 << 30 };

    fn cfg(text: &str, env: &[(&str, &str)]) -> Result<Config, String> {
        let env = |k: &str| env.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string());
        Config::build(text, Some("file".into()), &env, &M, Some(Path::new("/h/someone")))
    }

    #[test]
    fn defaults_follow_the_machine() {
        let c = cfg("", &[]).unwrap();
        assert_eq!((c.threads, c.max_runs, c.min_free), (16, 4, 10 << 30));
    }

    #[test]
    fn the_limit_for_the_load() {
        assert_eq!(cfg("", &[]).unwrap().max_load, Some(32.0));
        assert_eq!(cfg("max_load = 20", &[("BUILDQ_MAX_LOAD", "7.5")]).unwrap().max_load, Some(7.5));
        assert_eq!(cfg("max_load = off", &[]).unwrap().max_load, None);
        for bad in ["0", "0.9", "-3", "nan", "inf", "100001", "high"] {
            let e = cfg(&format!("max_load = {bad}"), &[]).unwrap_err();
            assert!(e.contains("max_load") && e.contains("load average"), "{e}");
        }
    }

    #[test]
    fn the_time_until_a_build_counts_as_first() {
        let after = |text: &str| cfg(text, &[]).map(|c| c.first_after);
        assert_eq!(after(""), Ok(Some(60.0)));
        assert_eq!(after("first_after = 0.5"), Ok(Some(0.5)));
        assert_eq!(after("first_after = off"), Ok(None));
        for bad in ["0", "-1", "NaN", "inf", "10081", "1h"] {
            let e = after(&format!("first_after = {bad}")).unwrap_err();
            assert!(e.contains("first_after") && e.contains("minutes"), "{e}");
        }
    }

    #[test]
    fn the_processors_that_must_be_free() {
        let free = |text: &str| cfg(text, &[]).map(|c| c.min_free_processors);
        // 16 threads, so at most 6 for one build.
        assert_eq!(free(""), Ok(Some(3)));
        assert_eq!(free("max_threads_per_run = 1"), Ok(Some(1)));
        assert_eq!(free("min_free_processors = 5"), Ok(Some(5)));
        assert_eq!(free("min_free_processors = 1000"), Ok(Some(16)), "more could never be free");
        assert_eq!(free("min_free_processors = off"), Ok(None));
        for bad in ["0", "-1", "some"] {
            assert!(free(&format!("min_free_processors = {bad}")).unwrap_err().contains("min_free_processors"));
        }
    }

    #[test]
    fn the_processors_for_one_build() {
        assert_eq!(cfg("", &[]).unwrap().processors_per_run, None);
        assert_eq!(cfg("processors_per_run = 12", &[]).unwrap().processors_per_run, Some(12));
        let c = cfg("processors_per_run = 12", &[("BUILDQ_PROCESSORS_PER_RUN", "off")]).unwrap();
        assert_eq!(c.processors_per_run, None);
        for bad in ["0", "-1", "many", "1025"] {
            assert!(
                cfg(&format!("processors_per_run = {bad}"), &[]).unwrap_err().contains("processors_per_run"),
                "{bad}"
            );
        }
    }

    #[test]
    fn the_marks_for_the_temperature() {
        assert_eq!(cfg("", &[]).unwrap().disk_temp, Some(Limits { high: 75.0, low: 68.0 }));
        // The general names are for the pressure only.
        let c = cfg("pressure_high = off\ndisk_temp_high = 80 C", &[("BUILDQ_DISK_TEMP_LOW", "70.5")]).unwrap();
        assert_eq!((c.pressure, c.disk_temp), ([None; 2], Some(Limits { high: 80.0, low: 70.5 })));
        assert_eq!(cfg("disk_temp_high = off", &[]).unwrap().disk_temp, None);
        for bad in [
            "disk_temp_high = 60",
            "disk_temp_low = 75",
            "disk_temp_low = off",
            "disk_temp_low = 19",
            "disk_temp_high = 111",
            "disk_temp_high = nan",
            "disk_temp_high = hot",
        ] {
            assert!(cfg(bad, &[]).unwrap_err().contains("disk_temp"), "{bad}");
        }
    }

    #[test]
    fn threads_for_one_build_and_pressure() {
        for (threads, per_run) in [(1, 1), (2, 2), (4, 2), (16, 6), (24, 8)] {
            assert_eq!(cfg(&format!("threads = {threads}"), &[]).unwrap().per_run, per_run);
        }
        assert_eq!(cfg("threads = 4\nmax_threads_per_run = 9", &[]).unwrap().per_run, 4);
        let c = cfg("pressure_low = 3%", &[("BUILDQ_PRESSURE_HIGH", "12.5")]).unwrap();
        assert_eq!(c.pressure, [Some(Limits { high: 12.5, low: 3.0 }); 2]);
        assert_eq!(cfg("pressure_high = off", &[]).unwrap().pressure, [None; 2]);
        // The exact name wins over the one for both, in any order; a variable wins over the file.
        let file = "disk_pressure_high = 40\npressure_high = 30\nmemory_pressure_low = 9";
        let want = [Some(Limits { high: 40.0, low: 5.0 }), Some(Limits { high: 30.0, low: 9.0 })];
        assert_eq!(cfg(file, &[]).unwrap().pressure, want);
        let c = cfg(file, &[("BUILDQ_PRESSURE_HIGH", "50")]).unwrap();
        assert_eq!(c.pressure.map(|p| p.unwrap().high), [50.0, 50.0]);
        for bad in ["pressure_high = 2", "pressure_low = off", "pressure_low = -1", "pressure_high = nan"] {
            assert!(cfg(bad, &[]).is_err(), "{bad}");
        }
    }

    #[test]
    fn environment_wins_over_the_file() {
        let c = cfg("threads = 6 # comment\n\nmax_runs=3\n", &[("BUILDQ_THREADS", "9")]).unwrap();
        assert_eq!((c.threads, c.max_runs), (9, 3));
    }

    #[test]
    fn never_more_builds_than_threads() {
        assert_eq!(cfg("threads = 1", &[]).unwrap().max_runs, 1);
        assert_eq!(cfg("threads = 2\nmax_runs = 9", &[]).unwrap().max_runs, 2);
    }

    #[test]
    fn a_command_in_quotes() {
        let c = cfg("top_command = \"grep '#' \"a b\"\" # note\ntop_filter = lane # note", &[]).unwrap();
        assert_eq!(c.top_command.as_deref(), Some("grep '#' \"a b\""));
        assert_eq!(c.top_filter, "lane");
    }

    #[test]
    fn sizes() {
        assert_eq!(size("8G", 0), Ok(Some(8 << 30)));
        assert_eq!(size("512mib", 0), Ok(Some(512 << 20)));
        assert_eq!(size("20%", 1000), Ok(Some(200)));
        assert_eq!(size("off", 9), Ok(None));
        assert_eq!(size("0", 9), Ok(Some(0)));
        for bad in ["", "G", "-1", "101%", "8X", "99999999999T", "1.5G"] {
            assert!(size(bad, 9).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_guard() {
        assert_eq!(cfg("", &[]).unwrap().guard, None);
        let id = "0123456789abcdef0123456789abcdef01234567";
        let text = format!(
            "guard_trusted = Ann Lee, ann@example.com\nguard_trusted = bob@example.com # new\n\
             guard_base = origin/main, refs/heads/main\nguard_allow = {id}"
        );
        let g = cfg(&text, &[]).unwrap().guard.unwrap();
        assert_eq!(g.trusted, ["Ann Lee", "ann@example.com", "bob@example.com"]);
        assert_eq!(g.base, ["refs/remotes/origin/main", "refs/heads/main"]);
        assert_eq!(g.allow, [id]);
        assert_eq!(cfg(&format!("{text}\nguard_trusted = off"), &[]).unwrap().guard, None);
        // Not from the environment.
        let c = cfg(&text, &[("BUILDQ_GUARD_TRUSTED", "off"), ("BUILDQ_GUARD_ALLOW", id)]).unwrap();
        assert_eq!(c.guard, Some(g));
        assert!(c.notes.iter().any(|n| n.contains("BUILDQ_GUARD_TRUSTED does nothing")), "{:?}", c.notes);
        for bad in [
            "guard_trusted =",
            "guard_trusted = a,,b",
            "guard_trusted = Ann <ann@example.com>",
            "guard_truste = a",
            "guard_base = origin/main",
            "guard_trusted = a\nguard_base = main",
            "guard_trusted = a\nguard_base = origin/*",
            "guard_trusted = a\nguard_base = --all/x",
            "guard_trusted = a\nguard_allow = 0123456",
        ] {
            assert!(cfg(bad, &[]).unwrap_err().contains("guard"), "{bad}");
        }
    }

    #[test]
    fn the_cluster() {
        let c = cfg("", &[]).unwrap().cluster;
        assert_eq!((c.port, c.guests, c.keep_days, c.min_free_disk), (47110, None, 14, 10 << 30));
        let text =
            "cluster_peers = 10.0.0.2, big-box:4000\ncluster_labels = gtk\ncluster_guests = 0\ncluster_port = 4000";
        let c = cfg(text, &[("BUILDQ_CLUSTER_NAME", "left")]).unwrap().cluster;
        assert_eq!((c.peers, c.labels), (vec!["10.0.0.2".to_string(), "big-box:4000".into()], vec!["gtk".to_string()]));
        assert_eq!((c.guests, c.port, c.name.as_str()), (Some(0), 4000, "left"));
        assert_eq!(cfg("cluster_peers = off", &[]).unwrap().cluster.peers, Vec::<String>::new());
        for bad in [
            "cluster_port = 0",
            "cluster_port = 70000",
            "cluster_peers = a b",
            "cluster_name = a\tb",
            "cluster_keep_days = 0",
        ] {
            assert!(cfg(bad, &[]).unwrap_err().contains("cluster"), "{bad}");
        }
    }

    #[test]
    fn mistakes_name_their_place() {
        assert!(cfg("\nthreads = many", &[]).unwrap_err().contains("line 2"));
        assert!(cfg("colour = red", &[]).unwrap().notes[0].contains("line 1: unknown setting `colour`"));
        assert!(cfg("threads", &[]).is_err());
        assert!(cfg("", &[("BUILDQ_THREADS", "0")]).unwrap_err().contains("BUILDQ_THREADS"));
        assert_eq!(cfg("dir = /a b", &[]).is_err(), sys::STATE_PATH_TRAVELS);
    }
}
