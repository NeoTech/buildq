//! Changing settings: the config file is read again while builds run, and
//! `buildq set` and `buildq top` write it.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::config::{environment, fixed_by, split_line, Config, Machine};
use crate::sys;

// ---- running builds take new values --------------------------------------------

/// Look at the file this often. A new file is used when it stayed the same from
/// one look to the next, because an editor may be in the middle of writing it.
const LOOK_MS: u64 = 1000;

/// None: no file.
type Stamp = Option<sys::Stamp>;

/// The settings of a process that lives for a while.
pub struct Live {
    pub cfg: Config,
    /// What is wrong with the file. `cfg` keeps the values from before.
    pub error: Option<String>,
    used: Option<Stamp>,
    seen: Option<Stamp>,
    next: u64,
}

impl Live {
    pub fn new(cfg: Config, error: Option<String>) -> Live {
        Live { cfg, error, used: None, seen: None, next: 0 }
    }

    /// True when there is something new. Cheap: call it as often as you like.
    pub fn look(&mut self) -> bool {
        let now = sys::now_ms();
        if now < self.next {
            return false;
        }
        self.next = now + LOOK_MS;
        let stamp = self.cfg.file.as_deref().and_then(sys::stamp);
        let quiet = self.seen.replace(stamp) == Some(stamp);
        if !quiet || self.used == Some(stamp) {
            return false;
        }
        self.used = Some(stamp);
        self.load()
    }

    /// Read the file now, as `look` does later.
    pub fn load(&mut self) -> bool {
        let old = (self.cfg.clone(), self.error.clone());
        match Config::load(&environment, &Machine::here()) {
            Ok(mut new) => {
                // These belong to the life of the process.
                new.dir.clone_from(&self.cfg.dir);
                new.log.clone_from(&self.cfg.log);
                self.cfg = new;
                self.error = None;
            }
            Err(e) => self.error = Some(e),
        }
        old != (self.cfg.clone(), self.error.clone())
    }
}

// ---- what can be changed ---------------------------------------------------------

pub struct Setting {
    pub name: &'static str,
    /// When a new value counts.
    pub when: &'static str,
    /// One step with an arrow key.
    #[cfg_attr(not(feature = "tui"), allow(dead_code))]
    pub step: usize,
}

const NOW: &str = "running builds, in about 3 s";
const NEXT: &str = "builds that start later";
const WAITING: &str = "waiting builds, in about 3 s";

pub const SETTINGS: [Setting; 14] = [
    Setting { name: "threads", when: NOW, step: 1 },
    Setting { name: "max_threads_per_run", when: NOW, step: 1 },
    Setting { name: "disk_pressure_high", when: NOW, step: 5 },
    Setting { name: "disk_pressure_low", when: NOW, step: 1 },
    Setting { name: "memory_pressure_high", when: NOW, step: 5 },
    Setting { name: "memory_pressure_low", when: NOW, step: 1 },
    Setting { name: "disk_temp_high", when: NOW, step: 1 },
    Setting { name: "disk_temp_low", when: NOW, step: 1 },
    Setting { name: "max_runs", when: NEXT, step: 1 },
    Setting { name: "min_free_memory", when: NEXT, step: 1 },
    Setting { name: "max_load", when: NEXT, step: 1 },
    Setting { name: "processors_per_run", when: NEXT, step: 1 },
    Setting { name: "min_free_processors", when: NEXT, step: 1 },
    Setting { name: "first_after", when: WAITING, step: 5 },
];

/// The value now, written as in the file.
pub fn value(cfg: &Config, name: &str) -> String {
    let [disk, memory] = cfg.pressure;
    let mark = |m: Option<f64>| m.map_or("off".into(), |v| v.to_string());
    match name {
        "threads" => cfg.threads.to_string(),
        "max_threads_per_run" => cfg.per_run.to_string(),
        "disk_pressure_high" => mark(disk.map(|l| l.high)),
        "disk_pressure_low" => mark(disk.map(|l| l.low)),
        "memory_pressure_high" => mark(memory.map(|l| l.high)),
        "memory_pressure_low" => mark(memory.map(|l| l.low)),
        "disk_temp_high" => mark(cfg.disk_temp.map(|l| l.high)),
        "disk_temp_low" => mark(cfg.disk_temp.map(|l| l.low)),
        "max_runs" => cfg.max_runs.to_string(),
        "min_free_memory" => match cfg.min_free {
            0 => "off".into(),
            b if b % (1 << 30) == 0 => format!("{}G", b >> 30),
            b => format!("{}M", b >> 20),
        },
        "max_load" => mark(cfg.max_load),
        "min_free_processors" => cfg.min_free_processors.map_or("off".into(), |n| n.to_string()),
        "first_after" => mark(cfg.first_after),
        "processors_per_run" => cfg.processors_per_run.map_or("off".into(), |n| n.to_string()),
        "paused" => if cfg.paused { "on" } else { "off" }.into(),
        _ => String::new(),
    }
}

/// Where the value comes from.
fn source(cfg: &Config, name: &str) -> String {
    if let Some(var) = fixed_by(&environment, name) {
        return format!("fixed by {var}");
    }
    let general = name.split_once('_').map_or(name, |(_, rest)| rest);
    let text = cfg.file.as_ref().and_then(|f| std::fs::read_to_string(f).ok()).unwrap_or_default();
    let named = |n: &str| text.lines().filter_map(split_line).flatten().any(|(k, _)| k == n);
    if named(name) || (general.starts_with("pressure_") && named(general)) {
        "file".into()
    } else {
        "default".into()
    }
}

/// `buildq set` without arguments.
pub fn list(cfg: &Config, error: Option<&str>) -> String {
    let file = cfg.file.as_ref().map_or("none".into(), |f| f.display().to_string());
    let mut out = format!("file: {file}\n");
    if let Some(e) = error {
        out += &format!("MISTAKE in the file: {e}\n(running builds keep their old values)\n");
    }
    for n in &cfg.notes {
        out += &format!("note: {n}\n");
    }
    let names = SETTINGS.iter().map(|s| (s.name, s.when)).chain([("paused", WAITING)]);
    for (name, when) in names {
        let when = sys::no_effect(name).map_or(format!("for {when}"), |why| format!("no effect: {why}"));
        out += &format!("{name:<22} {:<8} {:<34} {when}\n", value(cfg, name), source(cfg, name));
    }
    out
}

// ---- checks ------------------------------------------------------------------------

/// Is this a good file? Stricter than reading it, which must work with old files.
fn check(text: &str, file: &Path, names: &[&str], machine: &Machine) -> Result<(), String> {
    let home = sys::home(&environment);
    let c = Config::build(text, Some(file.into()), &|_| None, machine, home.as_deref())?;
    let [per_run, max_runs] = c.written;
    if c.threads > machine.processors {
        return Err(format!(
            "threads: {} is more than the {} processors of this machine",
            c.threads, machine.processors
        ));
    }
    for (name, v) in [("max_threads_per_run", per_run), ("max_runs", max_runs)] {
        if let Some(v) = v.filter(|v| *v > c.threads) {
            return Err(format!("{name}: {v} is more than threads ({}); change both", c.threads));
        }
    }
    for (limits, what) in c.pressure.iter().zip(["disk", "memory"]) {
        let Some(l) = limits else { continue };
        if l.low >= l.high {
            return Err(format!("{what}_pressure_low ({}) must be below {what}_pressure_high ({})", l.low, l.high));
        }
        // An old file may have a zero; a new value may not.
        for (v, end) in [(l.low, "low"), (l.high, "high")] {
            if v < 1.0 && names.iter().any(|n| *n == format!("{what}_pressure_{end}")) {
                return Err(format!("{what}_pressure_{end}: {v} is not a percentage from 1 to 100"));
            }
        }
    }
    if c.min_free > machine.memory {
        return Err("min_free_memory: more than this machine has".into());
    }
    Ok(())
}

// ---- writing -------------------------------------------------------------------------

/// Put `name = value` into the text. Everything else stays: comments, order,
/// unknown lines, line ends.
fn edit(text: &str, name: &str, value: &str) -> String {
    let mut lines: Vec<String> = text.split_inclusive('\n').map(String::from).collect();
    let has_name = |l: &String| matches!(split_line(l), Some(Ok((k, _))) if k == name);
    // When a name is there twice, the last one counts.
    let Some(line) = lines.iter_mut().rfind(|l| has_name(l)) else {
        if lines.last().is_some_and(|l| !l.ends_with('\n')) {
            lines.push("\n".into());
        }
        lines.push(format!("{name} = {value}\n"));
        return lines.concat();
    };
    if let Some((before, after)) = line.split_once('=') {
        let start = after.len() - after.trim_start_matches([' ', '\t']).len();
        let (space, rest) = after.split_at(start);
        // The old value ends at its quote, at a comment, or at the line end.
        let end = match rest.strip_prefix('"').and_then(|r| r.rfind('"')) {
            Some(q) => q + 2,
            None => rest.split('#').next().unwrap_or("").trim_end().len(),
        };
        // An empty value: the space belongs to the line end.
        let space = if end == 0 { " " } else { space };
        *line = format!("{before}={space}{value}{}", rest.get(end..).unwrap_or(""));
    }
    lines.concat()
}

/// The file with its text, as one reader saw it.
#[derive(Clone)]
pub struct Book {
    /// The real file, behind a link.
    path: PathBuf,
    /// None: there is no file yet.
    text: Option<String>,
}

pub enum Failed {
    /// Somebody else wrote the file since it was read.
    Changed,
    Other(String),
}

impl From<String> for Failed {
    fn from(e: String) -> Self {
        Failed::Other(e)
    }
}

impl Book {
    pub fn open(cfg: &Config) -> Result<Book, String> {
        let link = cfg.file.clone().ok_or("no place for a config file: set BUILDQ_CONFIG")?;
        let path = match sys::real_path(&link) {
            Ok(p) => p,
            Err(e) if e.kind() == ErrorKind::NotFound && link.symlink_metadata().is_err() => link,
            Err(e) => return Err(format!("cannot use {}: {e}", link.display())),
        };
        Ok(Book { text: read(&path)?, path })
    }

    /// Check the changes and write them. Nothing is written if one is wrong.
    pub fn save(&self, changes: &[(&str, String)]) -> Result<(), Failed> {
        let fail = |e: std::io::Error| Failed::Other(format!("cannot write {}: {e}", self.path.display()));
        let folder = match self.path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        std::fs::create_dir_all(folder).map_err(fail)?;
        // Two buildq at once: one after the other.
        let _lock = sys::lock_folder(folder).map_err(fail)?;
        if read(&self.path)? != self.text {
            return Err(Failed::Changed);
        }
        let old = self.text.as_deref().unwrap_or("");
        let new = changes.iter().fold(old.to_string(), |t, (name, value)| edit(&t, name, value));
        let names: Vec<&str> = changes.iter().map(|(n, _)| *n).collect();
        let machine = Machine::here();
        if let Err(e) = check(&new, &self.path, &names, &machine) {
            // Something odd that was there before and that the file can live with
            // must not stop, for example, a pause.
            let readable = Config::build(&new, None, &|_| None, &machine, Some(Path::new("/"))).is_ok();
            if !readable || check(old, &self.path, &names, &machine) != Err(e.clone()) {
                return Err(Failed::Other(e));
            }
        }
        if new == old {
            return Ok(());
        }
        let access = sys::access(&self.path);
        if self.text.is_some() {
            replace(&with_end(&self.path, ".bak"), old, access).map_err(fail)?;
        }
        replace(&self.path, &new, access).map_err(fail)
    }
}

fn read(path: &Path) -> Result<Option<String>, String> {
    match sys::patient(|| std::fs::read_to_string(path)) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

fn with_end(path: &Path, end: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(end);
    name.into()
}

/// Others see the old file or the new one, never a part of it.
fn replace(path: &Path, text: &str, access: sys::Access) -> std::io::Result<()> {
    let temporary = with_end(path, &format!(".new-{}", std::process::id()));
    let _ = std::fs::remove_file(&temporary);
    let result = sys::replace(&temporary, path, text, access);
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// `buildq set NAME VALUE`. Returns what to tell the user.
pub fn set(cfg: &Config, name: &str, value: &str) -> Result<String, String> {
    let both = |end: &str| vec![format!("disk_pressure_{end}"), format!("memory_pressure_{end}")];
    let names = match name {
        "pressure_high" => both("high"),
        "pressure_low" => both("low"),
        _ if name == "paused" || SETTINGS.iter().any(|s| s.name == name) => vec![name.to_string()],
        _ => {
            let known: Vec<&str> = SETTINGS.iter().map(|s| s.name).chain(["paused"]).collect();
            return Err(format!("cannot set `{name}`; this command knows {}", known.join(", ")));
        }
    };
    if value.is_empty() || value.contains(|c: char| c.is_control() || c == '#' || c == '"') {
        return Err(format!("{name}: this is not a value"));
    }
    let changes: Vec<(&str, String)> = names.iter().map(|n| (n.as_str(), value.to_string())).collect();
    loop {
        match Book::open(cfg)?.save(&changes) {
            Ok(()) => break,
            Err(Failed::Changed) => {}
            Err(Failed::Other(e)) => return Err(e),
        }
    }
    let mut out = format!("{name} = {value}\n");
    if let Some(var) = names.iter().find_map(|n| fixed_by(&environment, n)) {
        out += &format!("but {var} is set here, and that wins\n");
    }
    if let Some(why) = sys::no_effect(name).filter(|_| value != "off") {
        out += &format!("but it does nothing here: {why}\n");
    }
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const M: Machine = Machine { processors: 16, memory: 64 << 30 };

    #[test]
    fn an_edit_keeps_everything_else() {
        let old = "# mine\r\n  threads=8   # why\r\nfuture = x\n\nthreads = 9 # last\ntop_command = \"a # b\" # c";
        let new = edit(old, "threads", "4");
        assert_eq!(new, old.replace("threads = 9 #", "threads = 4 #"));
        assert_eq!(edit(old, "top_command", "z"), old.replace("\"a # b\"", "z"));
        assert_eq!(edit(old, "max_runs", "2"), format!("{old}\nmax_runs = 2\n"));
        assert_eq!(edit("", "paused", "on"), "paused = on\n");
        assert_eq!(edit("a=1\n#threads = 3\n", "threads", "4"), "a=1\n#threads = 3\nthreads = 4\n");
        assert_eq!(edit("threads=8\r\n", "threads", "4"), "threads=4\r\n");
        assert_eq!(edit("threads =\n", "threads", "4"), "threads = 4\n");
    }

    #[test]
    fn wrong_values_are_refused_with_their_name() {
        let ok = |t: &str| check(t, Path::new("f"), &SETTINGS.map(|s| s.name), &M);
        for good in [
            "",
            "threads = 16\nmax_threads_per_run = 16\nmax_runs = 16",
            "disk_pressure_high = off",
            "disk_temp_high = off",
            "disk_temp_high = 60\ndisk_temp_low = 50",
            "disk_pressure_low = 1\ndisk_pressure_high = 100",
            "min_free_memory = 10%",
            "max_load = off",
            "max_load = 40",
            "processors_per_run = off",
            "processors_per_run = 8",
            "min_free_processors = off",
            "min_free_processors = 8",
            "first_after = off",
            "first_after = 30",
            "unknown = 1",
        ] {
            assert_eq!(ok(good), Ok(()), "{good}");
        }
        for (bad, says) in [
            ("threads = 0", "from 1"),
            ("threads = 17", "16 processors"),
            ("threads = x", "threads"),
            ("threads = 4\nmax_threads_per_run = 5", "max_threads_per_run"),
            ("threads = 4\nmax_runs = 5", "max_runs"),
            ("max_runs = 0", "from 1"),
            ("disk_pressure_high = 5\ndisk_pressure_low = 5", "disk_pressure_low"),
            ("memory_pressure_low = 30", "memory_pressure_low"),
            ("memory_pressure_low = 0", "from 1"),
            ("disk_pressure_high = 101", "percentage"),
            ("disk_temp_high = 68", "disk_temp_low"),
            ("disk_temp_high = 200", "temperature"),
            ("min_free_memory = 65G", "min_free_memory"),
            ("max_load = 0", "load average"),
            ("processors_per_run = 0", "processors_per_run"),
            ("min_free_processors = 0", "min_free_processors"),
            ("first_after = 0", "minutes"),
            ("paused = maybe", "on"),
        ] {
            let e = ok(bad).unwrap_err();
            assert!(e.contains(says), "{bad}: {e}");
        }
    }
}
