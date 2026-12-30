//! The files of a tree go to another machine: only those that differ there.
//!
//! The sender lists its files with the SHA-256 of each. The receiver compares that
//! with what it has, names the files that it needs, gets them, and removes what the
//! sender had the last time and has no more. The same code brings named results
//! back, with the two machines in each other's place.
//!
//! The receiver trusts no name: a path stays below its root, and nothing is read
//! or written through a link.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use sha2::{Digest, Sha256};

use super::wire::{self, Channel, Get, Put};
use crate::sys;

/// More files than this in one tree are a mistake or an attack.
const MOST_FILES: usize = 2_000_000;
/// One part of a file in one message.
const PART: usize = 60_000;
const LONGEST_PATH: usize = 4096;

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    File {
        exec: bool,
        size: u64,
        hash: [u8; 32],
    },
    /// A link, and where it points. It is made again, and never followed.
    Link(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    /// From the root, with `/` between the parts.
    pub path: String,
    pub kind: Kind,
}

/// Where the files are. A path that begins with `target/` can be somewhere else:
/// the output of a build is not in the tree on a helper.
pub struct Roots {
    pub tree: PathBuf,
    pub target: Option<PathBuf>,
}

impl Roots {
    pub fn plain(tree: &Path) -> Roots {
        Roots { tree: tree.to_path_buf(), target: None }
    }

    fn of<'a>(&'a self, path: &'a str) -> (&'a Path, &'a str) {
        match (&self.target, path.strip_prefix("target/")) {
            (Some(target), Some(rest)) => (target, rest),
            _ => (&self.tree, path),
        }
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct Stats {
    pub files: usize,
    pub sent: usize,
    pub bytes: u64,
    pub removed: usize,
}

/// May this path come from another machine? Only plain names below the root.
pub fn valid(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= LONGEST_PATH
        && !path.contains(|c: char| c.is_control() || c == '\\' || sys::ODD_IN_NAMES.contains(&c))
        && path.split('/').all(|part| !part.is_empty() && part != "." && part != "..")
        // The same question to the system: nothing but names.
        && Path::new(path).components().all(|c| matches!(c, std::path::Component::Normal(_)))
}

// ---- what a side knows of its files ----------------------------------------------

/// A file as it was when its hash was made. While size and time are the same, the
/// file is not read again.
#[derive(Clone, PartialEq)]
struct Seen {
    size: u64,
    time: u128,
    hash: [u8; 32],
}

/// The files of the last transfer, by path.
#[derive(Default)]
pub struct Index(HashMap<String, Option<Seen>>);

impl Index {
    pub fn load(file: &Path) -> Index {
        let read = || -> Result<Index, String> {
            let bytes = fs::read(file).map_err(|e| e.to_string())?;
            let mut get = Get::new(&bytes);
            let mut index = Index::default();
            while !get.is_empty() {
                let path = get.text()?;
                let seen = match get.byte()? {
                    0 => None,
                    _ => {
                        let (size, high, low) = (get.number()?, get.number()?, get.number()?);
                        let hash = get.bytes()?.try_into().map_err(|_| "hash")?;
                        Some(Seen { size, time: u128::from(high) << 64 | u128::from(low), hash })
                    }
                };
                index.0.insert(path, seen);
            }
            Ok(index)
        };
        // A broken or missing file only means that all files are read again.
        read().unwrap_or_default()
    }

    pub fn save(&self, file: &Path) -> io::Result<()> {
        let mut put = Put::default();
        for (path, seen) in &self.0 {
            put = put.text(path);
            put = match seen {
                None => put.byte(0),
                Some(s) => {
                    put.byte(1).number(s.size).number((s.time >> 64) as u64).number(s.time as u64).bytes(&s.hash)
                }
            };
        }
        let new = file.with_extension("new");
        fs::write(&new, put.0)?;
        fs::rename(new, file)
    }
}

fn time_of(m: &fs::Metadata) -> u128 {
    m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos())
}

fn hash_file(path: &Path) -> io::Result<[u8; 32]> {
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0u8; 1 << 16];
    loop {
        match file.read(&mut buffer)? {
            0 => return Ok(hash.finalize().into()),
            n => hash.update(buffer.get(..n).unwrap_or_default()),
        }
    }
}

/// The hash of a file, from the index when the file looks as it did then.
fn hash_of(path: &Path, m: &fs::Metadata, known: Option<&Seen>) -> io::Result<Seen> {
    let (size, time) = (m.len(), time_of(m));
    match known {
        Some(s) if s.size == size && s.time == time => Ok(s.clone()),
        _ => Ok(Seen { size, time, hash: hash_file(path)? }),
    }
}

// ---- the sender ------------------------------------------------------------------

fn git(root: &Path, args: &[&str]) -> Option<Vec<u8>> {
    // No program of the repository runs for a list of files.
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["-c", "core.fsmonitor=false"])
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status.success().then_some(out.stdout)
}

/// The folder that goes to the other machine: the worktree of git around `from`,
/// or `from` itself.
pub fn root_of(from: &Path) -> PathBuf {
    git(from, &["rev-parse", "--show-toplevel"])
        .and_then(|out| String::from_utf8(out).ok())
        .map(|line| PathBuf::from(line.trim_end_matches(['\n', '\r'])))
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| from.to_path_buf())
}

/// All files that belong to the tree: what git knows and does not ignore, also
/// in the repositories inside it. Without git, everything but `.git` and `target`.
pub fn list(root: &Path) -> Result<Vec<String>, String> {
    let mut all = Vec::new();
    add(root, "", &mut all, 0)?;
    all.sort();
    all.dedup();
    Ok(all)
}

/// The list for a folder that is in no repository.
fn plain(root: &Path) -> Result<Vec<String>, String> {
    let mut all = Vec::new();
    walk(root, "", &["target", ".git"], &mut all)?;
    all.sort();
    Ok(all)
}

fn add(root: &Path, prefix: &str, all: &mut Vec<String>, depth: usize) -> Result<(), String> {
    let here = if prefix.is_empty() { root.to_path_buf() } else { root.join(prefix) };
    let join = |name: &str| if prefix.is_empty() { name.to_string() } else { format!("{prefix}/{name}") };
    let listed = if depth == 0 || here.join(".git").exists() {
        git(&here, &["ls-files", "-z", "--cached", "--others", "--exclude-standard"])
    } else {
        None
    };
    let names: Vec<String> = match listed {
        Some(out) => {
            let names: Result<Vec<String>, _> =
                out.split(|b| *b == 0).filter(|n| !n.is_empty()).map(|n| String::from_utf8(n.to_vec())).collect();
            names.map_err(|_| "a file name is not UTF-8: this tree cannot go to another machine")?
        }
        None => plain(&here)?,
    };
    for name in names {
        let name = name.trim_end_matches('/');
        // A repository inside: git names only its folder.
        let is_dir = fs::symlink_metadata(here.join(name)).is_ok_and(|m| m.is_dir());
        if is_dir && depth < 16 {
            add(root, &join(name), all, depth + 1)?;
        } else if !is_dir {
            all.push(join(name));
        }
    }
    Ok(())
}

/// The files below a folder. Follows no link.
fn walk(root: &Path, prefix: &str, skip: &[&str], all: &mut Vec<String>) -> Result<(), String> {
    let here = if prefix.is_empty() { root.to_path_buf() } else { root.join(prefix) };
    let fail = |e: io::Error| format!("cannot read {}: {e}", here.display());
    for entry in fs::read_dir(&here).map_err(fail)? {
        let entry = entry.map_err(fail)?;
        let name = entry.file_name().into_string().map_err(|_| "a file name is not UTF-8".to_string())?;
        if skip.contains(&name.as_str()) {
            continue;
        }
        let path = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
        if entry.file_type().map_err(fail)?.is_dir() {
            // Only the top folder has a `target` of its own.
            walk(root, &path, &[".git"], all)?;
        } else {
            all.push(path);
        }
        if all.len() > MOST_FILES {
            return Err(format!("more than {MOST_FILES} files"));
        }
    }
    Ok(())
}

/// Look at each file: kind, size and hash. A file that is gone is left out, and
/// so it goes away on the other side.
pub fn scan(roots: &Roots, paths: &[String], index: &mut Index) -> Result<Vec<Entry>, String> {
    let mut entries = Vec::with_capacity(paths.len());
    let mut next = Index::default();
    for path in paths {
        if !valid(path) {
            return Err(format!("the file name `{}` cannot go to another machine", crate::snapshot::clean(path)));
        }
        let (root, rest) = roots.of(path);
        let real = root.join(rest);
        let Ok(m) = fs::symlink_metadata(&real) else { continue };
        let fail = |e: io::Error| format!("cannot read {}: {e}", real.display());
        let kind = if m.file_type().is_symlink() {
            let to = fs::read_link(&real).map_err(fail)?;
            next.0.insert(path.clone(), None);
            Kind::Link(to.into_os_string().into_string().map_err(|_| "a link is not UTF-8".to_string())?)
        } else if m.is_file() {
            let seen = hash_of(&real, &m, index.0.get(path).and_then(Option::as_ref)).map_err(fail)?;
            let kind = Kind::File { exec: sys::is_executable(&m), size: seen.size, hash: seen.hash };
            next.0.insert(path.clone(), Some(seen));
            kind
        } else {
            continue;
        };
        entries.push(Entry { path: path.clone(), kind });
    }
    *index = next;
    Ok(entries)
}

/// The files and folders with these names, for the way back. Links are left out.
pub fn results(roots: &Roots, wanted: &[String]) -> Result<Vec<Entry>, String> {
    let mut paths = Vec::new();
    for name in wanted {
        let name = name.trim_end_matches('/');
        if !valid(name) {
            return Err(format!("`{}` is not a path inside the tree", crate::snapshot::clean(name)));
        }
        let (root, rest) = roots.of(name);
        let Some(real) = inside(root, rest, false).map_err(|e| e.to_string())? else { continue };
        match fs::symlink_metadata(&real) {
            Ok(m) if m.is_dir() => {
                let mut below = Vec::new();
                walk(&real, "", &[], &mut below)?;
                paths.extend(below.into_iter().map(|b| format!("{name}/{b}")));
            }
            Ok(m) if m.is_file() => paths.push(name.to_string()),
            _ => {}
        }
    }
    paths.sort();
    paths.dedup();
    let mut entries = scan(roots, &paths, &mut Index::default())?;
    entries.retain(|e| matches!(e.kind, Kind::File { .. }));
    Ok(entries)
}

fn put_entry(put: Put, e: &Entry) -> Put {
    let put = put.text(&e.path);
    match &e.kind {
        Kind::File { exec, size, hash } => put.byte(u8::from(*exec)).number(*size).bytes(hash),
        Kind::Link(to) => put.byte(2).text(to),
    }
}

fn get_entry(get: &mut Get) -> Result<Entry, String> {
    let path = get.text()?;
    let kind = match get.byte()? {
        exec @ (0 | 1) => {
            let size = get.number()?;
            Kind::File { exec: exec == 1, size, hash: get.bytes()?.try_into().map_err(|_| "a hash of a wrong length")? }
        }
        2 => Kind::Link(get.text()?),
        _ => return Err("a file of an unknown kind".into()),
    };
    Ok(Entry { path, kind })
}

/// Send the list, then the files that the other side asks for.
pub fn send(ch: &mut Channel, roots: &Roots, entries: &[Entry]) -> Result<Stats, String> {
    let io = |e: io::Error| format!("the connection ended: {e}");
    let mut put = Put::default();
    for e in entries {
        put = put_entry(put, e);
        if put.0.len() > wire::ROOM / 2 {
            ch.send(wire::MANIFEST, &std::mem::take(&mut put).0).map_err(io)?;
        }
    }
    ch.send(wire::MANIFEST, &put.0).map_err(io)?;
    ch.send(wire::MANIFEST_END, &[]).map_err(io)?;
    let mut wanted = Vec::new();
    loop {
        match ch.recv().map_err(io)? {
            (wire::WANT, body) => {
                let mut get = Get::new(&body);
                while !get.is_empty() {
                    wanted.push(usize::try_from(get.number()?).map_err(|_| "a number that cannot be")?);
                }
            }
            (wire::WANT_END, _) => break,
            (wire::NO, body) => return Err(Get::new(&body).text()?),
            (kind, _) => return Err(format!("an answer of kind {kind} to the list of files")),
        }
    }
    let mut stats = Stats { files: entries.len(), sent: wanted.len(), ..Stats::default() };
    let mut buffer = vec![0u8; PART];
    for i in wanted {
        let entry = entries.get(i).ok_or("the other side asks for a file that is not in the list")?;
        let (root, rest) = roots.of(&entry.path);
        let real = root.join(rest);
        let fail = |e: io::Error| format!("cannot read {}: {e}", real.display());
        let mut file = File::open(&real).map_err(fail)?;
        ch.send(wire::FILE, &Put::default().number(i as u64).0).map_err(io)?;
        loop {
            let n = file.read(&mut buffer).map_err(fail)?;
            if n == 0 {
                break;
            }
            ch.send(wire::DATA, buffer.get(..n).unwrap_or_default()).map_err(io)?;
            stats.bytes += n as u64;
        }
        ch.send(wire::FILE_END, &[]).map_err(io)?;
    }
    ch.send(wire::SENT, &[]).map_err(io)?;
    ch.expect(wire::SYNCED)?;
    Ok(stats)
}

// ---- the receiver ------------------------------------------------------------------

/// Remove it, whatever it is. Never follows a link.
fn remove(p: &Path) -> io::Result<()> {
    match fs::symlink_metadata(p) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
        Ok(m) if m.is_dir() => fs::remove_dir_all(p),
        Ok(_) => fs::remove_file(p),
    }
}

/// The place of `rest` below `root`, if every folder on the way is a real folder.
/// With `make`, what is in the way (a link, a file) is replaced by a folder.
/// Without it, None says that the way is not there.
fn inside(root: &Path, rest: &str, make: bool) -> io::Result<Option<PathBuf>> {
    let mut at = root.to_path_buf();
    let mut parts = rest.split('/').peekable();
    while let Some(part) = parts.next() {
        at.push(part);
        if parts.peek().is_none() {
            break;
        }
        match fs::symlink_metadata(&at) {
            Ok(m) if m.is_dir() => {}
            Ok(_) if make => {
                remove(&at)?;
                fs::create_dir(&at)?;
            }
            Err(e) if make && e.kind() == io::ErrorKind::NotFound => fs::create_dir(&at)?,
            _ => return Ok(None),
        }
    }
    Ok(Some(at))
}

/// Is a part of the list in the way of another part, as `a` is for `a/b`?
fn in_the_way(entries: &[Entry]) -> Option<&str> {
    let all: HashSet<&str> = entries.iter().map(|e| e.path.as_str()).collect();
    entries
        .iter()
        .map(|e| e.path.as_str())
        .find(|path| path.match_indices('/').any(|(i, _)| path.get(..i).is_some_and(|parent| all.contains(parent))))
}

/// What the receiver of a tree does.
pub struct Receive<'a> {
    pub roots: &'a Roots,
    /// What this side knows of its files from the last time.
    pub index: &'a Path,
    /// Take only paths that are one of these or below one of these.
    pub only: Option<&'a [String]>,
    /// Remove what was in the last list and is in this one no more.
    pub remove: bool,
    /// A place for one file on its way, on the same disk as the roots. None: a
    /// hidden name in the root of the file.
    pub part: Option<&'a Path>,
}

impl Receive<'_> {
    fn allowed(&self, path: &str) -> bool {
        self.only.is_none_or(|only| {
            only.iter()
                .map(|o| o.trim_end_matches('/'))
                .any(|o| path == o || path.strip_prefix(o).is_some_and(|rest| rest.starts_with('/')))
        })
    }

    /// The other half of `send`. On an error, the caller tells the other side.
    pub fn run(&self, ch: &mut Channel) -> Result<Stats, String> {
        let io = |e: io::Error| format!("the connection ended: {e}");
        let mut entries: Vec<Entry> = Vec::new();
        loop {
            match ch.recv().map_err(io)? {
                (wire::MANIFEST, body) => {
                    let mut get = Get::new(&body);
                    while !get.is_empty() {
                        entries.push(get_entry(&mut get)?);
                    }
                    if entries.len() > MOST_FILES {
                        return Err(format!("more than {MOST_FILES} files"));
                    }
                }
                (wire::MANIFEST_END, _) => break,
                (wire::NO, body) => return Err(Get::new(&body).text()?),
                (kind, _) => return Err(format!("a message of kind {kind} in the list of files")),
            }
        }
        let mut names = HashSet::new();
        for e in &entries {
            let shown = || crate::snapshot::clean(&e.path);
            if !valid(&e.path) {
                return Err(format!("refused: `{}` is not a path inside the tree", shown()));
            }
            if !self.allowed(&e.path) {
                return Err(format!("refused: `{}` was not asked for", shown()));
            }
            if !names.insert(e.path.as_str()) {
                return Err(format!("refused: `{}` is in the list twice", shown()));
            }
        }
        if let Some(path) = in_the_way(&entries) {
            return Err(format!("refused: `{}` is below something that is no folder", crate::snapshot::clean(path)));
        }

        // What is here already, and what must come.
        let old = Index::load(self.index);
        let mut new = Index::default();
        let mut wanted = Vec::new();
        let fail = |path: &str, e: io::Error| format!("{}: {e}", crate::snapshot::clean(path));
        for (i, e) in entries.iter().enumerate() {
            let (root, rest) = self.roots.of(&e.path);
            match &e.kind {
                Kind::Link(to) => {
                    let at = inside(root, rest, true).map_err(|x| fail(&e.path, x))?.ok_or("no place for a link")?;
                    if fs::read_link(&at).ok().as_deref() != Some(Path::new(to)) {
                        remove(&at).and_then(|()| sys::make_link(Path::new(to), &at)).map_err(|x| fail(&e.path, x))?;
                    }
                    new.0.insert(e.path.clone(), None);
                }
                Kind::File { exec, size, hash } => {
                    let at = inside(root, rest, false).map_err(|x| fail(&e.path, x))?;
                    let here = at.as_ref().and_then(|at| {
                        let m = fs::symlink_metadata(at).ok().filter(|m| m.is_file() && m.len() == *size)?;
                        let seen = hash_of(at, &m, old.0.get(&e.path).and_then(Option::as_ref)).ok()?;
                        (seen.hash == *hash).then_some((at, m, seen))
                    });
                    match here {
                        Some((at, m, seen)) => {
                            if sys::is_executable(&m) != *exec {
                                sys::set_executable(at, *exec).map_err(|x| fail(&e.path, x))?;
                            }
                            new.0.insert(e.path.clone(), Some(seen));
                        }
                        None => wanted.push(i),
                    }
                }
            }
        }
        let mut put = Put::default();
        for i in &wanted {
            put = put.number(*i as u64);
            if put.0.len() > wire::ROOM / 2 {
                ch.send(wire::WANT, &std::mem::take(&mut put).0).map_err(io)?;
            }
        }
        ch.send(wire::WANT, &put.0).map_err(io)?;
        ch.send(wire::WANT_END, &[]).map_err(io)?;

        // The files, in the order in which they were asked for.
        let mut stats = Stats { files: entries.len(), sent: wanted.len(), ..Stats::default() };
        for i in &wanted {
            let entry = entries.get(*i).ok_or("list")?;
            let Kind::File { exec, size, hash } = &entry.kind else { continue };
            let begin = ch.expect(wire::FILE)?;
            if Get::new(&begin).number()? != *i as u64 {
                return Err("refused: a file that was not asked for".into());
            }
            let fail = |e: io::Error| fail(&entry.path, e);
            let (root, rest) = self.roots.of(&entry.path);
            let part = match self.part {
                Some(part) => part.to_path_buf(),
                None => root.join(format!(".buildq-part-{}", std::process::id())),
            };
            let mut file = sys::create_private(&part).map_err(fail)?;
            let (mut sum, mut length) = (Sha256::new(), 0u64);
            loop {
                match ch.recv().map_err(io)? {
                    (wire::DATA, body) => {
                        length += body.len() as u64;
                        if length > *size {
                            let _ = fs::remove_file(&part);
                            return Err("refused: a file is longer than the list says".into());
                        }
                        sum.update(&body);
                        file.write_all(&body).map_err(fail)?;
                    }
                    (wire::FILE_END, _) => break,
                    (kind, _) => return Err(format!("a message of kind {kind} inside a file")),
                }
            }
            drop(file);
            let sum: [u8; 32] = sum.finalize().into();
            if length != *size || sum != *hash {
                let _ = fs::remove_file(&part);
                // It was written on the other side during the transfer.
                return Err(format!("`{}` changed while it was sent", crate::snapshot::clean(&entry.path)));
            }
            stats.bytes += length;
            let at = inside(root, rest, true).map_err(fail)?.ok_or("no place for a file")?;
            sys::set_executable(&part, *exec).map_err(fail)?;
            // A folder or a link with this name must go first; a file is replaced.
            if fs::symlink_metadata(&at).is_ok_and(|m| !m.is_file()) {
                remove(&at).map_err(fail)?;
            }
            fs::rename(&part, &at).map_err(fail)?;
            let m = fs::symlink_metadata(&at).map_err(fail)?;
            new.0.insert(entry.path.clone(), Some(Seen { size: *size, time: time_of(&m), hash: *hash }));
        }
        ch.expect(wire::SENT)?;

        if self.remove {
            for path in old.0.keys().filter(|p| !new.0.contains_key(*p) && valid(p)) {
                let (root, rest) = self.roots.of(path);
                if let Ok(Some(at)) = inside(root, rest, false) {
                    // Only what we put there: a file or a link, never a folder with
                    // the output of a build.
                    if fs::symlink_metadata(&at).is_ok_and(|m| !m.is_dir()) && fs::remove_file(&at).is_ok() {
                        stats.removed += 1;
                        // Folders that are empty now go too; `remove_dir` leaves the others.
                        let mut up = at.parent();
                        while let Some(dir) = up.filter(|d| *d != root && d.starts_with(root)) {
                            if fs::remove_dir(dir).is_err() {
                                break;
                            }
                            up = dir.parent();
                        }
                    }
                }
            }
        }
        new.save(self.index).map_err(|e| format!("cannot write {}: {e}", self.index.display()))?;
        ch.send(wire::SYNCED, &[]).map_err(io)?;
        Ok(stats)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::time::Duration;

    fn lab(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("buildq-sync-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn channels() -> (Channel, Channel) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let to = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || Channel::accept(listener.accept().unwrap().0, &[3; 32]));
        let client = Channel::connect(to, &[3; 32], Duration::from_secs(5)).ok().unwrap();
        (client, server.join().unwrap().ok().unwrap())
    }

    /// Send the tree `from` into `to`, as a caller and a helper do.
    #[cfg(unix)]
    fn copy(lab: &Path, from: &Path, to: &Path) -> Result<Stats, String> {
        let (mut a, mut b) = channels();
        let (index, part) = (lab.join("index"), lab.join("part"));
        let to = Roots::plain(to);
        fs::create_dir_all(&to.tree).unwrap();
        let from = Roots::plain(from);
        let sender = std::thread::spawn(move || {
            let entries = scan(&from, &plain(&from.tree).unwrap(), &mut Index::default()).unwrap();
            send(&mut a, &from, &entries)
        });
        let got = Receive { roots: &to, index: &index, only: None, remove: true, part: Some(&part) }.run(&mut b);
        if let Err(e) = &got {
            let _ = b.send(wire::NO, &Put::default().text(e).0);
        }
        let sent = sender.join().unwrap();
        sent.and(got)
    }

    /// A list that a member with bad intentions sends, and the answer to it.
    fn forged(lab: &Path, entries: &[Entry], only: Option<&[String]>) -> Result<Stats, String> {
        let (a, mut b) = channels();
        let (index, part) = (lab.join("index"), lab.join("part"));
        let to = Roots::plain(&lab.join("to"));
        fs::create_dir_all(&to.tree).unwrap();
        let body = entries.iter().fold(Put::default(), put_entry);
        a.send(wire::MANIFEST, &body.0).unwrap();
        a.send(wire::MANIFEST_END, &[]).unwrap();
        // It sends every file without being asked, with its content "x".
        for i in 0..entries.len() {
            a.send(wire::FILE, &Put::default().number(i as u64).0).unwrap();
            a.send(wire::DATA, b"x").unwrap();
            a.send(wire::FILE_END, &[]).unwrap();
        }
        a.send(wire::SENT, &[]).unwrap();
        Receive { roots: &to, index: &index, only, remove: true, part: Some(&part) }.run(&mut b)
    }

    fn file(path: &str) -> Entry {
        let hash = Sha256::digest(b"x").into();
        Entry { path: path.into(), kind: Kind::File { exec: false, size: 1, hash } }
    }

    #[test]
    fn names_that_leave_the_tree() {
        for good in ["a", "a/b.rs", "a b/ü", ".hidden/x", "a..b", "..."] {
            assert!(valid(good), "{good}");
        }
        for bad in ["", "/a", "a/", "a//b", "..", "../a", "a/../b", "a/./b", ".", "a\\b", "a\nb", "a\0b"] {
            assert!(!valid(bad), "{bad:?}");
        }
        assert!(!valid(&"a/".repeat(3000)));
    }

    #[test]
    fn a_list_with_an_escape_changes_nothing() {
        let lab = lab("escape");
        fs::write(lab.join("precious"), "mine").unwrap();
        for bad in ["../precious", "/etc/buildq-test", "a/../../precious", "a\\..\\precious", "to/../../precious"] {
            let e = forged(&lab, &[file("ok"), file(bad)], None).unwrap_err();
            assert!(e.contains("refused"), "{bad}: {e}");
            assert!(!lab.join("to/ok").exists(), "{bad}: nothing is written before the whole list is checked");
        }
        assert_eq!(fs::read_to_string(lab.join("precious")).unwrap(), "mine");
        // Twice the same name, and a file below a file.
        assert!(forged(&lab, &[file("a"), file("a")], None).unwrap_err().contains("twice"));
        assert!(forged(&lab, &[file("a"), file("a/b")], None).unwrap_err().contains("no folder"));
        // Results come back only where they were asked for.
        let only = ["out".to_string(), "report.xml".to_string()];
        assert!(forged(&lab, &[file("src/main.rs")], Some(&only)).unwrap_err().contains("not asked"));
        assert!(forged(&lab, &[file("outside")], Some(&only)).unwrap_err().contains("not asked"));
        assert!(forged(&lab, &[file("out/a"), file("report.xml")], Some(&only)).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_in_the_way_leads_nowhere() {
        use std::os::unix::fs::symlink;
        let lab = lab("links");
        let outside = lab.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("precious"), "mine").unwrap();
        // The last build left links in the copy: a folder, and a file.
        fs::create_dir_all(lab.join("to")).unwrap();
        symlink(&outside, lab.join("to/dir")).unwrap();
        symlink(outside.join("precious"), lab.join("to/file")).unwrap();
        // A link in the list itself is in the way of a file below it.
        let link = Entry { path: "dir".into(), kind: Kind::Link(outside.display().to_string()) };
        assert!(forged(&lab, &[link, file("dir/precious")], None).unwrap_err().contains("no folder"));
        forged(&lab, &[file("dir/precious"), file("file")], None).unwrap();
        assert_eq!(fs::read_to_string(outside.join("precious")).unwrap(), "mine");
        assert!(fs::symlink_metadata(lab.join("to/dir")).unwrap().is_dir());
        assert!(fs::symlink_metadata(lab.join("to/file")).unwrap().is_file());
        assert_eq!(fs::read_to_string(lab.join("to/dir/precious")).unwrap(), "x");
    }

    #[test]
    fn a_file_that_is_not_what_the_list_says() {
        let lab = lab("lie");
        let wrong = Entry { path: "a".into(), kind: Kind::File { exec: false, size: 1, hash: [0; 32] } };
        assert!(forged(&lab, &[wrong], None).unwrap_err().contains("changed"));
        let short = Entry { path: "a".into(), kind: Kind::File { exec: false, size: 0, hash: [0; 32] } };
        assert!(forged(&lab, &[short], None).unwrap_err().contains("longer"));
        assert!(!lab.join("to/a").exists());
    }

    #[cfg(unix)]
    #[test]
    fn only_what_changed_is_sent() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let lab = lab("changes");
        let (from, to) = (lab.join("from"), lab.join("to"));
        fs::create_dir_all(from.join("src/deep")).unwrap();
        for (name, text) in [("src/a.rs", "a"), ("src/deep/b.rs", "b"), ("gone.rs", "g"), ("old name", "n")] {
            fs::write(from.join(name), text).unwrap();
        }
        fs::write(from.join("run.sh"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(from.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        symlink("src/a.rs", from.join("link")).unwrap();
        symlink("/nowhere/at/all", from.join("dangling")).unwrap();
        let first = copy(&lab, &from, &to).unwrap();
        assert_eq!((first.files, first.sent, first.removed), (7, 5, 0));
        assert_eq!(fs::read_link(to.join("link")).unwrap(), Path::new("src/a.rs"));
        assert_eq!(fs::read_link(to.join("dangling")).unwrap(), Path::new("/nowhere/at/all"));
        assert_eq!(fs::metadata(to.join("run.sh")).unwrap().permissions().mode() & 0o111, 0o111);
        assert_eq!(fs::metadata(to.join("src/a.rs")).unwrap().permissions().mode() & 0o111, 0);
        // Nothing changed: nothing is sent.
        assert_eq!(copy(&lab, &from, &to).unwrap().sent, 0);

        // The build there made its own files. They stay.
        fs::create_dir_all(to.join("out")).unwrap();
        fs::write(to.join("out/made"), "by the build").unwrap();
        // One file changed, one deleted with its folder, one renamed, one bit, one link.
        fs::write(from.join("src/a.rs"), "A").unwrap();
        fs::remove_dir_all(from.join("src/deep")).unwrap();
        fs::remove_file(from.join("gone.rs")).unwrap();
        fs::rename(from.join("old name"), from.join("new name")).unwrap();
        fs::set_permissions(from.join("run.sh"), fs::Permissions::from_mode(0o644)).unwrap();
        fs::remove_file(from.join("link")).unwrap();
        symlink("run.sh", from.join("link")).unwrap();
        let second = copy(&lab, &from, &to).unwrap();
        assert_eq!((second.files, second.sent, second.removed), (5, 2, 3));
        assert_eq!(fs::read_to_string(to.join("src/a.rs")).unwrap(), "A");
        assert_eq!(fs::read_to_string(to.join("new name")).unwrap(), "n");
        assert!(!to.join("gone.rs").exists() && !to.join("old name").exists() && !to.join("src/deep").exists());
        assert_eq!(fs::metadata(to.join("run.sh")).unwrap().permissions().mode() & 0o111, 0);
        assert_eq!(fs::read_link(to.join("link")).unwrap(), Path::new("run.sh"));
        assert_eq!(fs::read_to_string(to.join("out/made")).unwrap(), "by the build");

        // The build there changed a file of the tree: it is made right again.
        fs::write(to.join("src/a.rs"), "changed there").unwrap();
        assert_eq!(copy(&lab, &from, &to).unwrap().sent, 1);
        assert_eq!(fs::read_to_string(to.join("src/a.rs")).unwrap(), "A");
    }

    #[test]
    fn git_says_which_files_belong_to_the_tree() {
        let lab = lab("git");
        let tree = lab.join("tree");
        fs::create_dir_all(tree.join("src")).unwrap();
        fs::create_dir_all(tree.join("target/debug")).unwrap();
        let run = |args: &[&str]| {
            let ok = Command::new("git").arg("-C").arg(&tree).args(args).output().is_ok_and(|o| o.status.success());
            assert!(ok, "git {args:?}");
        };
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        run(&["init", "--quiet"]);
        for (name, text) in [("src/kept.rs", "k"), ("src/deleted.rs", "d"), (".gitignore", "target\n*.log\n")] {
            fs::write(tree.join(name), text).unwrap();
        }
        run(&["add", "."]);
        run(&["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "--quiet", "-m", "one"]);
        // Not committed: a new file, a change, a deleted file. Ignored: the output.
        fs::write(tree.join("src/new.rs"), "n").unwrap();
        fs::write(tree.join("src/kept.rs"), "K").unwrap();
        fs::remove_file(tree.join("src/deleted.rs")).unwrap();
        fs::write(tree.join("target/debug/big"), "o").unwrap();
        fs::write(tree.join("build.log"), "l").unwrap();
        assert_eq!(root_of(&tree.join("src")).canonicalize().unwrap(), tree.canonicalize().unwrap());
        let paths = list(&tree).unwrap();
        assert_eq!(paths, [".gitignore", "src/deleted.rs", "src/kept.rs", "src/new.rs"]);
        let entries = scan(&Roots::plain(&tree), &paths, &mut Index::default()).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(names, [".gitignore", "src/kept.rs", "src/new.rs"], "a deleted file is not in the list");
        // Without git, everything but the output goes.
        let all: Vec<String> = plain(&tree).unwrap();
        assert_eq!(all, [".gitignore", "build.log", "src/kept.rs", "src/new.rs"]);
    }

    #[test]
    fn a_hash_is_made_once() {
        let lab = lab("index");
        fs::write(lab.join("a"), "one").unwrap();
        let roots = Roots::plain(&lab);
        let mut index = Index::default();
        let first = scan(&roots, &["a".into()], &mut index).unwrap();
        index.save(&lab.join("index")).unwrap();
        // The index lies about the hash: when size and time are the same, it is believed.
        let mut loaded = Index::load(&lab.join("index"));
        loaded.0.get_mut("a").unwrap().as_mut().unwrap().hash = [9; 32];
        let second = scan(&roots, &["a".into()], &mut loaded).unwrap();
        assert!(matches!(second[0].kind, Kind::File { hash, .. } if hash == [9; 32]));
        // A new size is read again.
        fs::write(lab.join("a"), "three").unwrap();
        let third = scan(&roots, &["a".into()], &mut loaded).unwrap();
        assert!(third[0] != first[0] && matches!(third[0].kind, Kind::File { size: 5, .. }));
    }
}
