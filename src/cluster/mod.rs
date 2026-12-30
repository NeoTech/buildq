//! Several machines share the waiting builds. CLUSTER.md has the design.
//!
//! - `wire.rs`: the encrypted connection and the bytes of a message.
//! - `sync.rs`: the files of a tree, and the results on their way back.
//! - `serve.rs`: a machine that helps: `buildq cluster serve`.
//! - `client.rs`: a build that goes to another machine.
//! - this file: the secret, the file of a project, the commands, the status.

mod client;
mod serve;
mod service;
mod sync;
mod wire;

use std::ffi::OsString;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

pub use client::{plan, Away, Granted, Plan};

use crate::config::{split_line, Config};
use crate::snapshot::clean;
use crate::state::Shared;
use crate::sys::{self, Exit};
use wire::{Get, Put};

/// A variable that keeps every build on this machine, whatever else is set.
pub const STAY: &str = "BUILDQ_ANYWHERE";

/// The variables that go with a build when they are set. Never all of them: the
/// environment of a caller has its logins in it.
const TRAVELS: [&str; 6] =
    ["RUSTFLAGS", "RUSTDOCFLAGS", "RUST_BACKTRACE", "CARGO_TERM_COLOR", "CARGO_INCREMENTAL", "CARGO_NET_OFFLINE"];

// ---- the secret ---------------------------------------------------------------

const CODE: &str = "bq1";
const LETTERS: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

/// A sum that finds a typing mistake in the code. It protects nothing.
fn check_sum(bytes: &[u8]) -> [u8; 2] {
    let (a, b) =
        bytes.iter().fold((0u32, 0u32), |(a, b), x| ((a + u32::from(*x)) % 255, (a + b + u32::from(*x)) % 255));
    [a as u8, b as u8]
}

/// The secret as a line that a person can copy: letters in groups of five.
fn code_of(secret: &[u8; 32]) -> String {
    let bytes = [secret.as_slice(), &check_sum(secret)].concat();
    let (mut bits, mut have, mut out) = (0u32, 0, String::from(CODE));
    let mut letters = 0;
    let mut push = |five: u32, out: &mut String| {
        if letters % 5 == 0 {
            out.push('-');
        }
        letters += 1;
        out.push(char::from(LETTERS.get(five as usize & 31).copied().unwrap_or(b'a')));
    };
    for b in bytes {
        bits = bits << 8 | u32::from(b);
        have += 8;
        while have >= 5 {
            have -= 5;
            push(bits >> have, &mut out);
        }
    }
    if have > 0 {
        push(bits << (5 - have), &mut out);
    }
    out
}

fn secret_of(code: &str) -> Result<[u8; 32], String> {
    let wrong = "this is not the code of a cluster: copy the whole line that `buildq cluster new` printed";
    let text: String = code.chars().filter(|c| !c.is_whitespace() && *c != '-').collect::<String>().to_lowercase();
    let letters = text.strip_prefix(CODE).ok_or(wrong)?;
    let (mut bits, mut have, mut bytes) = (0u32, 0, Vec::new());
    for l in letters.bytes() {
        let five = LETTERS.iter().position(|x| *x == l).ok_or(wrong)?;
        bits = bits << 5 | five as u32;
        have += 5;
        if have >= 8 {
            have -= 8;
            bytes.push((bits >> have) as u8);
        }
    }
    let (secret, sum) = bytes.split_at_checked(32).ok_or(wrong)?;
    if sum != check_sum(secret) {
        return Err("the code has a typing mistake".into());
    }
    secret.try_into().map_err(|_| wrong.into())
}

/// Beside the config file, so that it moves with it.
fn secret_file(cfg: &Config) -> Option<PathBuf> {
    cfg.file.as_ref()?.parent().map(|dir| dir.join("cluster-secret"))
}

/// Is this machine in a cluster? One look at one file, and nothing else.
pub fn is_on(cfg: &Config) -> bool {
    secret_file(cfg).is_some_and(|f| f.exists())
}

/// The secret. None: this machine is in no cluster.
fn secret(cfg: &Config) -> Result<Option<[u8; 32]>, String> {
    let Some(file) = secret_file(cfg) else { return Ok(None) };
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {}: {e}", file.display())),
    };
    if !sys::only_owner_reads(&file).unwrap_or(false) {
        return Err(format!(
            "{} can be read by others: that is no secret. `chmod 600` it, or make a new one",
            file.display()
        ));
    }
    secret_of(&text).map(Some).map_err(|e| format!("{}: {e}", file.display()))
}

fn keep_secret(cfg: &Config, secret: &[u8; 32]) -> Result<PathBuf, String> {
    let file = secret_file(cfg).ok_or("no place for the config file, so none for the secret: set BUILDQ_CONFIG")?;
    let fail = |e: std::io::Error| format!("cannot write {}: {e}", file.display());
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(fail)?;
    }
    // Never a moment in which others can read it.
    let _ = std::fs::remove_file(&file);
    let mut f = sys::create_private(&file).map_err(fail)?;
    f.write_all(format!("{}\n", code_of(secret)).as_bytes()).map_err(fail)?;
    Ok(file)
}

/// 32 bytes from the generator of the system, through the library of the protocol.
fn new_secret() -> Result<[u8; 32], String> {
    let params = "Noise_NNpsk0_25519_ChaChaPoly_SHA256".parse().map_err(|e| format!("noise: {e}"))?;
    let pair = snow::Builder::new(params).generate_keypair().map_err(|e| format!("no random numbers: {e}"))?;
    pair.private.as_slice().try_into().map_err(|_| "no random numbers".into())
}

// ---- what the machines tell each other -----------------------------------------

/// What a machine says about itself to the members.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Info {
    /// Changes with each start of `serve`. A machine knows itself by it.
    pub id: u64,
    pub name: String,
    pub system: String,
    pub version: String,
    pub threads: u64,
    pub busy: u64,
    pub runs: u64,
    pub max_runs: u64,
    pub waiting: u64,
    pub guests: u64,
    pub max_guests: u64,
    pub memory: u64,
    pub free: u64,
    pub labels: Vec<String>,
}

impl Info {
    fn put(&self) -> Vec<u8> {
        let p = Put::default().number(self.id).text(&self.name).text(&self.system).text(&self.version);
        let numbers = [self.threads, self.busy, self.runs, self.max_runs, self.waiting, self.guests, self.max_guests];
        let p = numbers.iter().fold(p, |p, n| p.number(*n));
        p.number(self.memory).number(self.free).texts(&self.labels).0
    }

    fn get(bytes: &[u8]) -> Result<Info, String> {
        let mut g = Get::new(bytes);
        Ok(Info {
            id: g.number()?,
            name: g.text()?,
            system: g.text()?,
            version: g.text()?,
            threads: g.number()?,
            busy: g.number()?,
            runs: g.number()?,
            max_runs: g.number()?,
            waiting: g.number()?,
            guests: g.number()?,
            max_guests: g.number()?,
            memory: g.number()?,
            free: g.number()?,
            labels: g.texts()?,
        })
    }
}

/// The system and the kind of processor of this machine, as `linux/x86_64`.
pub fn system() -> String {
    format!("{}/{}", std::env::consts::OS, std::env::consts::ARCH)
}

pub fn own_name(cfg: &Config) -> String {
    if !cfg.cluster.name.is_empty() {
        return cfg.cluster.name.clone();
    }
    sys::host_name().map(|n| clean(&n)).filter(|n| !n.is_empty()).unwrap_or_else(|| "nameless".into())
}

/// The question of a build to a helper.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Ask {
    /// The name of the caller's machine and the folder of its tree: together they
    /// name the copy on the helper.
    pub from: String,
    pub root: String,
    pub systems: Vec<String>,
    pub labels: Vec<String>,
    pub memory: u64,
    /// Programs that must be there.
    pub tools: Vec<String>,
}

impl Ask {
    fn put(&self) -> Vec<u8> {
        let p = Put::default().text(&self.from).text(&self.root).texts(&self.systems).texts(&self.labels);
        p.number(self.memory).texts(&self.tools).0
    }

    fn get(bytes: &[u8]) -> Result<Ask, String> {
        let mut g = Get::new(bytes);
        Ok(Ask {
            from: g.text()?,
            root: g.text()?,
            systems: g.texts()?,
            labels: g.texts()?,
            memory: g.number()?,
            tools: g.texts()?,
        })
    }
}

/// The command for the helper.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Run {
    /// The folder of the caller inside its tree; empty for the root.
    pub folder: String,
    pub command: Vec<String>,
    /// Names and values in turn.
    pub env: Vec<String>,
    /// Names and the first line of their `--version` in turn.
    pub tools: Vec<String>,
    pub results: Vec<String>,
}

impl Run {
    fn put(&self) -> Vec<u8> {
        let p = Put::default().text(&self.folder).texts(&self.command).texts(&self.env);
        p.texts(&self.tools).texts(&self.results).0
    }

    fn get(bytes: &[u8]) -> Result<Run, String> {
        let mut g = Get::new(bytes);
        Ok(Run { folder: g.text()?, command: g.texts()?, env: g.texts()?, tools: g.texts()?, results: g.texts()? })
    }
}

/// The first line of what `TOOL --version` writes, in this folder. Empty when
/// the tool does not say it.
fn version_of(tool: &str, folder: &Path, env: &[String]) -> String {
    let mut c = std::process::Command::new(tool);
    c.arg("--version").current_dir(folder).stdin(std::process::Stdio::null());
    // Without this, rustup would load a toolchain that is missing.
    c.env("RUSTUP_AUTO_INSTALL", "0").stderr(std::process::Stdio::null());
    for [name, value] in env.as_chunks::<2>().0 {
        c.env(name, value);
    }
    let out = sys::patient(|| c.output()).ok().filter(|o| o.status.success());
    out.and_then(|o| String::from_utf8_lossy(&o.stdout).lines().next().map(|l| l.trim().to_string()))
        .unwrap_or_default()
}

/// Is a program with this name in the PATH?
fn has_tool(name: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else { return false };
    // On Windows a tool is `name.exe`, or a script such as `npm.cmd`.
    let names = ["", std::env::consts::EXE_SUFFIX, ".cmd", ".bat"].map(|ending| format!("{name}{ending}"));
    std::env::split_paths(&path).any(|dir| names.iter().any(|n| dir.join(n).is_file()))
}

// ---- the file of a project -------------------------------------------------------

/// `.buildq` in the root of a tree: what the builds of this project need elsewhere.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Project {
    /// The first words of the commands that may go to another machine.
    pub anywhere: Vec<Vec<String>>,
    pub results: Vec<String>,
    pub env: Vec<String>,
    pub needs: Vec<String>,
    pub labels: Vec<String>,
    pub systems: Vec<String>,
    pub memory: u64,
}

impl Project {
    pub fn parse(text: &str) -> Result<Project, String> {
        let mut p = Project::default();
        let list = |v: &str| v.split(',').map(|w| w.trim().to_string()).filter(|w| !w.is_empty()).collect::<Vec<_>>();
        for (i, line) in text.lines().enumerate() {
            let Some(pair) = split_line(line) else { continue };
            let (key, value) = pair.map_err(|e| format!("line {}: {e}", i + 1))?;
            match key {
                "anywhere" => {
                    p.anywhere.extend(list(value).iter().map(|c| c.split_whitespace().map(String::from).collect()))
                }
                "results" => p.results.extend(list(value)),
                "env" => p.env.extend(list(value)),
                "needs" => p.needs.extend(list(value)),
                "labels" => p.labels.extend(list(value)),
                "systems" => p.systems.extend(list(value)),
                "memory" => {
                    p.memory = crate::config::bytes(value).map_err(|e| format!("line {}: memory: {e}", i + 1))?;
                }
                _ => return Err(format!("line {}: unknown name `{}`", i + 1, clean(key))),
            }
        }
        Ok(p)
    }

    /// May this command go? `all` lets every command go.
    pub fn allows(&self, command: &[String]) -> bool {
        self.anywhere.iter().any(|rule| {
            matches!(rule.as_slice(), [all] if all == "all")
                || (!rule.is_empty() && command.len() >= rule.len() && command.iter().zip(rule).all(|(c, r)| c == r))
        })
    }
}

// ---- what the serve program found --------------------------------------------------

/// A machine in the list of the serve program.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Peer {
    pub address: String,
    /// Why it is no member, or does not answer. Empty: all is well.
    pub fault: String,
    pub info: Info,
}

/// The list, and what the serve program says about its own machine.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Found {
    pub own: Info,
    pub port: u16,
    pub peers: Vec<Peer>,
}

fn state_folder(cfg: &Config) -> PathBuf {
    cfg.dir.join("cluster")
}

fn line_of(address: &str, fault: &str, i: &Info) -> String {
    let numbers = [i.id, i.threads, i.busy, i.runs, i.max_runs, i.waiting, i.guests, i.max_guests, i.memory, i.free];
    let texts = [address, fault, &i.name, &i.system, &i.version, &i.labels.join(",")];
    let plain = |t: &str| t.replace(|c: char| c.is_control(), " ");
    let mut fields: Vec<String> = texts.iter().map(|t| plain(t)).collect();
    fields.extend(numbers.iter().map(u64::to_string));
    fields.join("\t")
}

fn peer_of(line: &str) -> Option<Peer> {
    let f: Vec<&str> = line.split('\t').collect();
    let [address, fault, name, system, version, labels, numbers @ ..] = f.as_slice() else { return None };
    let n: Vec<u64> = numbers.iter().map(|n| n.parse().ok()).collect::<Option<_>>()?;
    let [id, threads, busy, runs, max_runs, waiting, guests, max_guests, memory, free] = n.as_slice() else {
        return None;
    };
    let info = Info {
        id: *id,
        name: name.to_string(),
        system: system.to_string(),
        version: version.to_string(),
        threads: *threads,
        busy: *busy,
        runs: *runs,
        max_runs: *max_runs,
        waiting: *waiting,
        guests: *guests,
        max_guests: *max_guests,
        memory: *memory,
        free: *free,
        labels: labels.split(',').filter(|l| !l.is_empty()).map(String::from).collect(),
    };
    Some(Peer { address: address.to_string(), fault: fault.to_string(), info })
}

impl Found {
    fn text(&self) -> String {
        let own = line_of(&self.port.to_string(), "", &self.own);
        let peers: String = self.peers.iter().map(|p| line_of(&p.address, &p.fault, &p.info) + "\n").collect();
        format!("{own}\n{peers}")
    }

    /// What a running serve program wrote. None: none runs here.
    pub fn read(cfg: &Config) -> Option<Found> {
        let folder = state_folder(cfg);
        // Its lock is held while it lives. A file without it is old.
        let lock = sys::open_to_look(&folder.join("serve.lock")).ok()?;
        if !sys::is_locked(&lock, 0) {
            return None;
        }
        let text = std::fs::read_to_string(folder.join("peers")).ok()?;
        let mut lines = text.lines();
        let own = peer_of(lines.next()?)?;
        Some(Found { port: own.address.parse().ok()?, own: own.info, peers: lines.filter_map(peer_of).collect() })
    }
}

/// A note for `--status`: this build runs on another machine now. It counts while
/// its lock is held, so a build that was killed leaves no line behind.
pub struct AwayNote {
    file: PathBuf,
    _lock: sys::LockFile,
}

/// Far behind the text: a locked byte cannot be read on every system.
const NOTE_LOCK: i64 = 1 << 20;

impl AwayNote {
    fn new(cfg: &Config, text: &str) -> Option<AwayNote> {
        let folder = state_folder(cfg);
        sys::private_folder(&folder).ok()?;
        let file = folder.join(format!("away-{}", std::process::id()));
        std::fs::write(&file, text.replace(|c: char| c.is_control(), " ")).ok()?;
        let lock = sys::open_shared(&file).ok()?;
        sys::try_lock(&lock, NOTE_LOCK).ok()?.then_some(AwayNote { file, _lock: lock })
    }
}

impl Drop for AwayNote {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
    }
}

/// The builds of this machine that run on another one.
fn away(cfg: &Config) -> Vec<String> {
    let Ok(all) = std::fs::read_dir(state_folder(cfg)) else { return Vec::new() };
    let notes = all.flatten().filter(|e| e.file_name().to_string_lossy().starts_with("away-"));
    let mut lines: Vec<String> = notes
        .filter(|e| sys::open_to_look(&e.path()).is_ok_and(|f| sys::is_locked(&f, NOTE_LOCK)))
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .map(|text| format!("  away             {}", clean(&text)))
        .collect();
    lines.sort();
    lines
}

fn gib(bytes: u64) -> String {
    format!("{:.0} GiB", bytes as f64 / (1u64 << 30) as f64)
}

/// The lines about the cluster for `--status`, `top` and `buildq cluster`. Empty
/// when this machine is in none.
pub fn lines(cfg: &Config) -> Vec<String> {
    if !is_on(cfg) {
        return Vec::new();
    }
    let Some(found) = Found::read(cfg) else {
        let fixed = cfg.cluster.peers.len();
        let mut out = vec![format!(
            "cluster  `buildq cluster serve` does not run here: this machine helps nobody, and a build asks only \
             the {fixed} of cluster_peers"
        )];
        out.extend(away(cfg));
        return out;
    };
    let own = &found.own;
    let mut out = vec![format!(
        "cluster  helps as `{}` on port {}, guests {} of at most {}, {} other machines",
        clean(&own.name),
        found.port,
        own.guests,
        own.max_guests,
        found.peers.iter().filter(|p| p.fault.is_empty()).count()
    )];
    for p in &found.peers {
        let i = &p.info;
        out.push(match p.fault.as_str() {
            "" => format!(
                "  {:<16} {:<15} threads {}/{}  runs {}/{}  waiting {}  guests {}/{}  free {}  {}{}",
                clean(&i.name),
                clean(&i.system),
                i.busy,
                i.threads,
                i.runs,
                i.max_runs,
                i.waiting,
                i.guests,
                i.max_guests,
                gib(i.free),
                clean(&i.version),
                if i.labels.is_empty() { String::new() } else { format!("  [{}]", clean(&i.labels.join(", "))) },
            ),
            fault => format!("  {:<16} {}", clean(&p.address), clean(fault)),
        });
    }
    out.extend(away(cfg));
    out
}

// ---- the commands ------------------------------------------------------------------

pub const HELP: &str = "\
Several machines share the waiting builds (see README.md, \"Extra machines\").

  buildq cluster new       make a cluster on this machine and show its code
  buildq cluster join      put this machine into a cluster; asks for the code
  buildq cluster serve     help the others: take their builds while this machine has room
  buildq cluster service   show how `serve` starts with the system; --install does it
  buildq cluster code      show the code again, for one more machine
  buildq cluster leave     forget the cluster
  buildq cluster           show the machines

  buildq --anywhere [--result PATH] COMMAND
                           run it on another machine when this one is full
";

fn print(text: &str) -> Exit {
    let ok = std::io::stdout().write_all(text.as_bytes()).is_ok();
    Exit::with(i32::from(!ok))
}

/// `buildq cluster ...`.
pub fn command(cfg: &Config, words: &[String]) -> Result<Exit, String> {
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let in_one = "this machine is in a cluster already: `buildq cluster code` shows its code, `buildq cluster leave` \
                  forgets it";
    let in_none = "this machine is in no cluster: `buildq cluster new` makes one, `buildq cluster join` enters one";
    match words.as_slice() {
        [] => {
            let lines = lines(cfg);
            // A mistake in the secret file is said here, not hidden behind "none".
            secret(cfg)?;
            Ok(print(&if lines.is_empty() { format!("{in_none}\n") } else { lines.join("\n") + "\n" }))
        }
        ["--help" | "-h" | "help"] => Ok(print(HELP)),
        ["new"] => {
            if is_on(cfg) {
                return Err(in_one.into());
            }
            let secret = new_secret()?;
            let file = keep_secret(cfg, &secret)?;
            Ok(print(&format!(
                "A new cluster. Its secret is in {}.\n\nOn each other machine:\n\n    buildq cluster join\n    \
                 buildq cluster serve\n\n`join` asks for this code:\n\n    {}\n\nKeep it like a password: who has it \
                 can run commands on every machine that serves this cluster.\nHere, `buildq cluster serve` finds \
                 the others; `buildq --anywhere COMMAND` uses them.\n",
                file.display(),
                code_of(&secret)
            )))
        }
        ["code"] => match secret(cfg)? {
            Some(secret) => Ok(print(&format!("{}\n", code_of(&secret)))),
            None => Err(in_none.into()),
        },
        ["join"] => {
            let input = std::io::stdin();
            if input.is_terminal() {
                let _ = std::io::stderr().write_all(b"The code of the cluster (from `buildq cluster new`): ");
            }
            let mut line = String::new();
            input.lock().read_line(&mut line).map_err(|e| format!("cannot read the code: {e}"))?;
            let new = secret_of(&line)?;
            match secret(cfg) {
                Ok(Some(old)) if old != new => return Err(in_one.into()),
                _ => {}
            }
            let file = keep_secret(cfg, &new)?;
            Ok(print(&format!(
                "This machine is in the cluster. The secret is in {}.\nTo help the others: buildq cluster serve\n",
                file.display()
            )))
        }
        ["leave"] => {
            let file = secret_file(cfg).filter(|f| f.exists()).ok_or(in_none)?;
            std::fs::remove_file(&file).map_err(|e| format!("cannot remove {}: {e}", file.display()))?;
            Ok(print("This machine is in no cluster any more. A running `buildq cluster serve` ends by itself.\n"))
        }
        ["serve"] => serve::serve(cfg),
        ["service", rest @ ..] => service::command(cfg, rest).map(|text| print(&text)),
        [other, ..] => Err(format!("cluster: unknown word `{}`; try buildq cluster --help", clean(other))),
    }
}

/// buildq started by its own serve program, around the build of a guest.
pub fn enter(args: &[OsString]) -> Option<Result<Exit, String>> {
    serve::enter(args)
}

/// The builds that this machine runs for others, as the queue sees them.
fn guest_key(tree: &str) -> String {
    format!("cluster-{tree}")
}

/// How many builds of the queue belong to guests: (running, waiting).
fn guests_in_queue(shared: Option<&Shared>, keys: &[u64]) -> (usize, usize) {
    use crate::state::Phase;
    let all = shared.map(|s| s.others(None)).unwrap_or_default();
    let count = |phase| all.iter().filter(|(_, r)| r.phase == phase && keys.contains(&r.key)).count();
    (count(Phase::Running), count(Phase::Waiting))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn the_code_comes_back_as_the_secret() {
        let secret: [u8; 32] = std::array::from_fn(|i| (i * 37 + 5) as u8);
        let code = code_of(&secret);
        assert!(code.starts_with("bq1-") && code.len() < 80, "{code}");
        assert_eq!(secret_of(&code), Ok(secret));
        // As a person types it: capitals, spaces, no dashes.
        let typed = format!("  {} \n", code.to_uppercase().replace('-', " "));
        assert_eq!(secret_of(&typed), Ok(secret));
        // One wrong letter is found, and so is a half code.
        let mut wrong: Vec<char> = code.chars().collect();
        wrong[10] = if wrong[10] == 'a' { 'b' } else { 'a' };
        assert!(secret_of(&wrong.iter().collect::<String>()).unwrap_err().contains("typing"));
        for bad in ["", "bq1", "bq1-abc", "hello", &code[..40], "bq1-1111"] {
            assert!(secret_of(bad).is_err(), "{bad}");
        }
        assert_ne!(new_secret().unwrap(), new_secret().unwrap());
    }

    #[test]
    fn messages_survive_the_wire() {
        let info = Info {
            id: 7,
            name: "left".into(),
            system: "linux/x86_64".into(),
            version: "1.2.3".into(),
            threads: 12,
            busy: 3,
            runs: 1,
            max_runs: 3,
            waiting: 2,
            guests: 1,
            max_guests: 2,
            memory: 32 << 30,
            free: 20 << 30,
            labels: vec!["gtk".into(), "gpu".into()],
        };
        assert_eq!(Info::get(&info.put()), Ok(info.clone()));
        assert!(Info::get(&info.put()[..20]).is_err());
        let ask = Ask { from: "a".into(), root: "/x y".into(), systems: vec![system()], memory: 5, ..Ask::default() };
        assert_eq!(Ask::get(&ask.put()), Ok(ask));
        let run = Run {
            folder: "sub".into(),
            command: vec!["sh".into(), "-c".into(), "a 'b' \"c\"\n$d".into()],
            ..Run::default()
        };
        assert_eq!(Run::get(&run.put()), Ok(run));
        // The list on the disk, with a name that tries to add a line.
        let odd = Info { name: "two\nlines\there".into(), ..info.clone() };
        let found = Found {
            own: info.clone(),
            port: 4000,
            peers: vec![
                Peer { address: "10.0.0.2:4000".into(), fault: String::new(), info: odd },
                Peer { address: "10.0.0.3:4000".into(), fault: "does not answer".into(), info: Info::default() },
            ],
        };
        let text = found.text();
        assert_eq!(text.lines().count(), 3);
        let peers: Vec<Peer> = text.lines().skip(1).filter_map(peer_of).collect();
        assert_eq!((peers[0].info.name.as_str(), peers[0].info.threads), ("two lines here", 12));
        assert_eq!(peers[1].fault, "does not answer");
        assert_eq!(peer_of("too\tshort"), None);
    }

    #[test]
    fn the_file_of_a_project() {
        let p = Project::parse(
            "# what may go\nanywhere = cargo test, cargo clippy --all-targets\nresults = target/report.xml, out/\n\
             needs = protoc\nmemory = 2G\nenv = MY_FLAG\nlabels = gtk\nsystems = linux/x86_64, linux/aarch64\n",
        )
        .unwrap();
        let words = |t: &str| t.split_whitespace().map(String::from).collect::<Vec<_>>();
        assert!(p.allows(&words("cargo test --release")));
        assert!(p.allows(&words("cargo clippy --all-targets -- -D warnings")));
        assert!(!p.allows(&words("cargo clippy")) && !p.allows(&words("cargo publish")) && !p.allows(&words("cargo")));
        assert!(!p.allows(&words("nice cargo test")) && !p.allows(&[]));
        assert_eq!((p.memory, p.results.len(), p.systems.len()), (2 << 30, 2, 2));
        assert!(Project::parse("anywhere = all").unwrap().allows(&words("make")));
        assert!(!Project::default().allows(&words("cargo test")));
        assert!(Project::parse("anywere = all").unwrap_err().contains("line 1"));
        assert!(Project::parse("memory = much").is_err());
    }
}
