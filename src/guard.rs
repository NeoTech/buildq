//! Code of people that the owner of the machine does not trust runs only in a box.
//!
//! Before a build without `--box` waits in the queue, this looks at the commits
//! that the folder has and the trusted branches do not have. It is a guard against
//! mistakes: names in commits can be forged. What it cannot see is in README.md.
//!
//! When something cannot be told, the build is refused and the message says why.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::time::{Duration, Instant};

use crate::config::{Config, Guard};
use crate::snapshot::clean;
use crate::sys;

/// Exit code of a build that the guard refused.
pub const REFUSED: i32 = 122;

/// For all questions to git about one folder. Normally they take some milliseconds.
const LIMIT: Duration = Duration::from_secs(10);

/// What the user typed, for the message.
pub struct Asked<'a> {
    pub first: bool,
    pub key: Option<&'a str>,
    pub command: &'a [OsString],
}

/// Err: the build must not start; the text says why.
pub fn check(cfg: &Config, asked: &Asked) -> Result<(), String> {
    let Some(guard) = &cfg.guard else { return Ok(()) };
    let here = std::env::current_dir().map_err(|e| format!("refused: cannot find the current folder: {e}"))?;
    look(guard, &here).map_err(|r| r.text(&here, asked, asked.command, false))?;
    if let Some((folder, rest)) = named_folder(asked.command, &here, &|n| std::env::var(n).ok()) {
        // A folder that is not there: the command itself will say so.
        if let Some(folder) = fs::canonicalize(folder).ok().filter(|f| f.is_dir() && *f != here) {
            look(guard, &folder).map_err(|r| r.text(&folder, asked, &rest, true))?;
        }
    }
    Ok(())
}

// ---- one folder ------------------------------------------------------------------

#[derive(Debug)]
struct Refused {
    why: String,
    /// What the box should build, if that is known.
    commit: Option<String>,
}

impl From<String> for Refused {
    fn from(why: String) -> Refused {
        Refused { why, commit: None }
    }
}

impl Refused {
    fn text(&self, folder: &Path, asked: &Asked, command: &[OsString], cd: bool) -> String {
        let folder = plain(&folder.display().to_string());
        let mut call = if cd { format!("cd {} && ", quoted(&folder)) } else { String::new() };
        call += "buildq --box ";
        call += self.commit.as_deref().map_or("COMMIT", |c| c.get(..12).unwrap_or(c));
        if asked.first {
            call += " --first";
        }
        if let Some(k) = asked.key {
            call += &format!(" --key {}", quoted(k));
        }
        if command.first().is_some_and(|c| c.as_encoded_bytes().starts_with(b"-")) {
            call += " --";
        }
        for word in command {
            call += &format!(" {}", quoted(&word.to_string_lossy()));
        }
        let only = if sys::box_limits().is_none() { " (a box works only on Linux)" } else { "" };
        format!(
            "refused: {}\n  folder: {}\nCode that is not trusted runs only in a box{only}:\n  {call}\n\
             If this is wrong, ask the owner of this machine. README.md of buildq: \"The guard\".",
            self.why,
            clean(&folder)
        )
    }
}

/// The path as people write it: Windows puts `\\?\` before a full path, and no shell goes there.
fn plain(path: &str) -> String {
    match path.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest.into(),
        _ => path.into(),
    }
}

/// A word for the shell, on one line.
fn quoted(word: &str) -> String {
    let word = clean(word);
    if !word.is_empty() && word.chars().all(|c| c.is_ascii_alphanumeric() || "_./+-,@%=:".contains(c)) {
        return word;
    }
    format!("'{}'", word.replace('\'', "'\\''"))
}

fn look(guard: &Guard, folder: &Path) -> Result<(), Refused> {
    let git = Git { folder, end: Instant::now() + LIMIT };
    // One call for all, because each one takes time. The last line is not there
    // when HEAD has no commit yet.
    let ask = ["rev-parse", "--is-shallow-repository", "--git-path", "shallow", "--git-path", "MERGE_HEAD"];
    let has_git = folder.ancestors().any(|f| f.join(".git").symlink_metadata().is_ok());
    let out = match git.run(&[&ask[..], &["--quiet", "--verify", "HEAD"]].concat()) {
        // Neither git nor a repository.
        Err(_) if !has_git && !git.late() => return Ok(()),
        Err(e) => return Err(e.into()),
        Ok(out) => out,
    };
    if !out.status.success() && !out.error.is_empty() {
        if !has_git && out.error.contains("not a git repository") {
            return Ok(());
        }
        return Err(out.failed("rev-parse").into());
    }
    let mut lines = out.text.lines();
    let (Some(shallow), Some(cuts), Some(merge)) = (lines.next(), lines.next(), lines.next()) else {
        return Err(out.failed("rev-parse").into());
    };
    let head = lines.next().map(String::from);
    let mut tips: Vec<String> = head.iter().cloned().collect();
    // A merge that is not committed yet: its files are here already.
    match fs::read_to_string(folder.join(merge)) {
        Ok(text) => tips.extend(text.split_whitespace().map(String::from)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("cannot read {merge}: {e}").into()),
    }
    if !tips.iter().all(|t| is_id(t)) {
        return Err("git named a commit that is none".to_string().into());
    }
    let refuse = |why: String| Refused { why, commit: head.clone() };
    if tips.is_empty() {
        // No commit at all, so nobody else's either.
        return Ok(());
    }
    let cuts = match shallow {
        "false" => String::new(),
        _ => fs::read_to_string(folder.join(cuts)).map_err(|e| refuse(format!("cannot read {cuts}: {e}")))?,
    };
    let cuts: HashSet<&str> = cuts.split_whitespace().collect();

    let base = Base::find(guard, &git).map_err(refuse)?;
    let mut ask = vec!["rev-list", "--topo-order", "--encoding=UTF-8", "--format=%P%x00%an%x00%ae%x00%cn%x00%ce"];
    ask.extend(tips.iter().map(String::as_str));
    ask.push("--not");
    ask.extend(base.found.iter().map(|(_, id)| id.as_str()));
    ask.push("--");
    let out = git.run(&ask).map_err(refuse)?;
    if !out.status.success() {
        return Err(refuse(out.failed("rev-list")));
    }
    let seen = outside(guard, &out.text, &cuts).map_err(refuse)?;
    let why = match (&seen.first, &seen.cut) {
        (Some(c), _) => {
            let more = match seen.count {
                1 => String::new(),
                n => format!("\n  and {} more", n - 1),
            };
            format!("this code has a commit of somebody who is not trusted\n{}{more}", c.text())
        }
        (None, Some(id)) => format!(
            "the history here ends at commit {id} (a shallow clone), so nobody can tell what is before it\n  \
             `git fetch --unshallow` gets the rest"
        ),
        (None, None) => return Ok(()),
    };
    Err(refuse(format!("{why}\n  {}", base.text())))
}

/// The trusted branches.
struct Base {
    /// Name and commit.
    found: Vec<(String, String)>,
    missing: Vec<String>,
}

impl Base {
    fn find(guard: &Guard, git: &Git) -> Result<Base, String> {
        let mut base = Base { found: Vec::new(), missing: Vec::new() };
        if guard.base.is_empty() {
            return Ok(base);
        }
        let mut ask = vec!["for-each-ref", "--format=%(objectname) %(refname)"];
        ask.extend(guard.base.iter().map(String::as_str));
        let out = git.run(&ask)?;
        if !out.status.success() {
            return Err(out.failed("for-each-ref"));
        }
        for name in &guard.base {
            // git also lists what is below a name, so compare the whole name.
            let line = out.text.lines().filter_map(|l| l.split_once(' ')).find(|(id, n)| n == name && is_id(id));
            let short = name.strip_prefix("refs/remotes/").unwrap_or(name).to_string();
            match line {
                Some((id, _)) => base.found.push((short, id.to_string())),
                None => base.missing.push(short),
            }
        }
        Ok(base)
    }

    fn text(&self) -> String {
        let found: Vec<&str> = self.found.iter().map(|(n, _)| n.as_str()).collect();
        match (found.as_slice(), self.missing.as_slice()) {
            ([], []) => "guard_base names no trusted branch, so the whole history counts".into(),
            ([], missing) => format!(
                "no trusted branch is here, so the whole history counts; missing: {}\n  \
                 `git fetch` may get it, or the main branch has another name here (guard_base)",
                missing.join(", ")
            ),
            (found, _) => format!("not in {}; if it was merged there, `git fetch` first", found.join(", ")),
        }
    }
}

#[derive(Debug, PartialEq)]
struct Commit {
    id: String,
    /// Name and address.
    author: [String; 2],
    committer: [String; 2],
}

impl Commit {
    fn text(&self) -> String {
        let who = |[name, mail]: &[String; 2]| {
            let short = |s: &str| clean(s).chars().take(100).collect::<String>();
            format!("{} <{}>", short(name), short(mail))
        };
        let committer = match self.committer == self.author {
            true => String::new(),
            false => format!("\n  committer: {}", who(&self.committer)),
        };
        format!("  commit: {}\n  author: {}{committer}", self.id, who(&self.author))
    }
}

#[derive(Debug, Default)]
struct Seen {
    /// The newest one that is not trusted.
    first: Option<Commit>,
    count: usize,
    /// A commit whose parents a shallow clone does not have.
    cut: Option<String>,
}

/// Reads the list of git, in which each commit comes before its parents.
fn outside(guard: &Guard, text: &str, cuts: &HashSet<&str>) -> Result<Seen, String> {
    let mut seen = Seen::default();
    let mut allowed: HashSet<&str> = guard.allow.iter().map(String::as_str).collect();
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let id = line.strip_prefix("commit ").filter(|id| is_id(id));
        let fields: Option<Vec<&str>> = lines.next().map(|l| l.split('\0').collect());
        let (Some(id), Some([parents, an, ae, cn, ce])) = (id, fields.as_deref()) else {
            return Err("cannot understand the list of commits of git".into());
        };
        // Who read a commit has read all that was there before it.
        if allowed.contains(id) {
            allowed.extend(parents.split(' '));
            continue;
        }
        if cuts.contains(id) {
            seen.cut.get_or_insert_with(|| id.to_string());
        }
        if !(is_trusted(guard, an, ae) && is_trusted(guard, cn, ce)) {
            seen.count += 1;
            let of = |name: &str, mail: &str| [name.to_string(), mail.to_string()];
            seen.first.get_or_insert_with(|| Commit { id: id.into(), author: of(an, ae), committer: of(cn, ce) });
        }
    }
    Ok(seen)
}

/// An entry with an `@` is an address, any other one a name. So nobody becomes
/// trusted by taking the address of another one as a name.
fn is_trusted(guard: &Guard, name: &str, mail: &str) -> bool {
    guard.trusted.iter().any(|t| if t.contains('@') { t.eq_ignore_ascii_case(mail) } else { t == name })
}

/// A full commit id, SHA-1 or SHA-256.
pub fn is_id(id: &str) -> bool {
    matches!(id.len(), 40 | 64) && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

// ---- git -------------------------------------------------------------------------

struct Git<'a> {
    folder: &'a Path,
    end: Instant,
}

#[derive(Debug)]
struct Answer {
    status: ExitStatus,
    text: String,
    error: String,
}

impl Answer {
    fn failed(&self, what: &str) -> String {
        let error: Vec<String> = self.error.lines().take(8).map(clean).collect();
        format!("git {what} does not work here, so nobody can tell whose code this is\n  {}", error.join("\n  "))
    }
}

impl Git<'_> {
    fn late(&self) -> bool {
        Instant::now() >= self.end
    }

    fn run(&self, args: &[&str]) -> Result<Answer, String> {
        let mut c = Command::new("git");
        c.current_dir(self.folder);
        // They can name another repository, other settings, or programs to start.
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().to_ascii_uppercase().starts_with("GIT_") {
                c.env_remove(name);
            }
        }
        // Only commands that start no program are used here (no `git log`, which can
        // start gpg). The rest is for the case that a later git does more.
        c.args(["--no-pager", "-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null"]);
        c.args(["-c", "advice.graftFileDeprecated=false"]);
        c.args(args)
            .env("LC_ALL", "C")
            .env_remove("LANGUAGE")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TERMINAL_PROMPT", "0")
            // The real history, without local changes of it.
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_GRAFT_FILE", "/dev/null")
            // Never the network.
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_ALLOW_PROTOCOL", "")
            .env("GIT_DISCOVERY_ACROSS_FILESYSTEM", "1");
        limited(&mut c, self.end)
    }
}

/// Runs it, but not longer than until `end`.
fn limited(c: &mut Command, end: Instant) -> Result<Answer, String> {
    let mut child = c
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run git, so nobody can tell whose code this is: {e}"))?;
    let (tell, hear) = channel();
    let pipes: [Option<Box<dyn Read + Send>>; 2] =
        [child.stdout.take().map(|p| Box::new(p) as _), child.stderr.take().map(|p| Box::new(p) as _)];
    for (i, pipe) in pipes.into_iter().enumerate() {
        let tell = tell.clone();
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let read = pipe.map_or(Ok(0), |mut p| p.read_to_end(&mut bytes));
            let _ = tell.send((i, read.map(|_| String::from_utf8_lossy(&bytes).into_owned())));
        });
    }
    drop(tell);
    let mut texts = [String::new(), String::new()];
    let done = (|| {
        for _ in 0..2 {
            let (i, text) = hear.recv_timeout(end.saturating_duration_since(Instant::now())).map_err(|e| match e {
                RecvTimeoutError::Timeout => "git takes too long, so nobody can tell whose code this is",
                RecvTimeoutError::Disconnected => "cannot read what git says",
            })?;
            if let Some(place) = texts.get_mut(i) {
                *place = text.map_err(|_| "cannot read what git says")?;
            }
        }
        Ok::<(), &str>(())
    })();
    if let Err(e) = done {
        let _ = child.kill();
        let _ = child.wait();
        return Err(e.into());
    }
    // Its output is closed, so it is at its end.
    let status = child.wait().map_err(|e| format!("git: {e}"))?;
    let [text, error] = texts;
    Ok(Answer { status, text, error })
}

// ---- a folder that the command names -----------------------------------------------

type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

/// The folder of `sh -c "cd FOLDER && ..."` and of `git -C FOLDER ...`, and the
/// command without it. Only when it is sure where that leads.
fn named_folder(command: &[OsString], here: &Path, env: Env) -> Option<(PathBuf, Vec<OsString>)> {
    let [program, option, word, rest @ ..] = command else { return None };
    let name = Path::new(program).file_stem()?.to_str()?;
    if name == "git" && option == "-C" {
        let rest = std::iter::once(program).chain(rest).cloned().collect();
        return Some((here.join(word), rest));
    }
    let option_ok = option.to_str().and_then(|o| o.strip_prefix('-')?.strip_suffix('c'));
    if !["sh", "bash", "dash", "zsh", "ksh"].contains(&name)
        || !option_ok.is_some_and(|o| o.chars().all(|c| "eulx".contains(c)))
    {
        return None;
    }
    // A shell goes `..` in the path as the user sees it, not as the disk has it.
    let seen = env("PWD")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && fs::canonicalize(p).ok() == fs::canonicalize(here).ok());
    let mut folder = seen.unwrap_or_else(|| here.to_path_buf());
    let mut script = word.to_str()?;
    let mut moved = false;
    while let Some((to, after)) = leading_cd(script, env) {
        folder = straight(&folder.join(to));
        script = after;
        moved = true;
    }
    let words = [program.as_os_str(), option, OsStr::new(script)].map(OsString::from);
    moved.then(|| (folder, words.into_iter().chain(rest.iter().cloned()).collect()))
}

/// `cd FOLDER && REST` or `cd FOLDER; REST`, only with a plain name.
fn leading_cd<'a>(script: &'a str, env: Env) -> Option<(PathBuf, &'a str)> {
    let text = script.trim_start().strip_prefix("cd")?;
    let text = text.strip_prefix([' ', '\t'])?.trim_start_matches([' ', '\t']);
    let (word, after, bare) = match text.chars().next()? {
        q @ ('\'' | '"') => {
            let (word, after) = text.get(1..)?.split_once(q)?;
            if q == '"' && word.contains(['$', '`', '\\', '!']) {
                return None;
            }
            (word, after, false)
        }
        _ => {
            let plain = |c: char| c.is_alphanumeric() || "_./+-,@%=:~".contains(c);
            let (word, after) = text.split_at(text.find(|c| !plain(c)).unwrap_or(text.len()));
            (word, after, true)
        }
    };
    let after = after.trim_start_matches([' ', '\t']);
    let after = after.strip_prefix("&&").or_else(|| after.strip_prefix([';', '\n']))?;
    if word.is_empty() || word.starts_with('-') {
        return None;
    }
    let to = match word.strip_prefix('~').filter(|_| bare) {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            PathBuf::from(env("HOME").filter(|h| !h.is_empty())?).join(rest.trim_start_matches('/'))
        }
        // The home of another user.
        Some(_) => return None,
        None => PathBuf::from(word),
    };
    // With CDPATH, a shell looks for such a name in other places first.
    let fixed = matches!(to.components().next(), Some(c) if !matches!(c, Component::Normal(_)));
    if !fixed && env("CDPATH").is_some_and(|p| !p.is_empty()) {
        return None;
    }
    Some((to, after.trim_start()))
}

/// Without `.` and `..`, and without a look at the disk.
fn straight(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            part => out.push(part),
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn guard(trusted: &[&str], allow: &[String]) -> Guard {
        Guard { trusted: trusted.iter().map(|t| t.to_string()).collect(), base: Vec::new(), allow: allow.to_vec() }
    }

    #[test]
    fn a_folder_is_named_as_a_shell_wants_it() {
        assert_eq!(plain(r"\\?\D:\a\theirs"), r"D:\a\theirs");
        // Without its prefix this one would be another place.
        assert_eq!(plain(r"\\?\UNC\host\a"), r"\\?\UNC\host\a");
        assert_eq!(plain("/home/me/theirs"), "/home/me/theirs");
    }

    #[test]
    fn a_name_is_exact_and_an_address_has_no_case() {
        let g = guard(&["ann@example.com", "Build Robot"], &[]);
        assert!(is_trusted(&g, "whoever", "Ann@Example.com"));
        assert!(is_trusted(&g, "Build Robot", "x@example.com"));
        for (name, mail) in [
            ("build robot", "x@example.com"),
            ("Build Robot 2", "x@example.com"),
            ("ann@example.com", "x@example.com"),
            ("x", "Build Robot"),
            ("x", "joann@example.com"),
            ("", ""),
        ] {
            assert!(!is_trusted(&g, name, mail), "{name} <{mail}>");
        }
    }

    /// The list of git for commits (number, parents, author, committer).
    fn list(commits: &[(u8, &[u8], &str, &str)]) -> String {
        let line = |(n, parents, a, c): &(u8, &[u8], &str, &str)| {
            let parents: Vec<String> = parents.iter().map(|p| id(*p)).collect();
            format!("commit {}\n{}\0{a}\0{a}@x\0{c}\0{c}@x\n", id(*n), parents.join(" "))
        };
        commits.iter().map(line).collect()
    }

    fn id(n: u8) -> String {
        format!("{n:040x}")
    }

    #[test]
    fn an_allowed_commit_covers_what_is_before_it() {
        let text = list(&[(4, &[3], "me", "me"), (3, &[2], "out", "me"), (2, &[1], "me", "out"), (1, &[], "me", "me")]);
        let count =
            |allow: &[String], text: &str| outside(&guard(&["me"], allow), text, &HashSet::new()).unwrap().count;
        assert_eq!(count(&[], &text), 2);
        assert_eq!(count(&[id(2)], &text), 1);
        assert_eq!(count(&[id(3)], &text), 0);
        assert_eq!(count(&[id(4)], &text), 0);
        assert!(outside(&guard(&["me"], &[]), "commit x\n", &HashSet::new()).is_err());
    }

    #[test]
    fn folders_that_a_command_names() {
        let env = |n: &str| (n == "HOME").then(|| "/home/me".to_string());
        let of = |words: &[&str], env: Env| {
            let words: Vec<OsString> = words.iter().map(OsString::from).collect();
            let (folder, rest) = named_folder(&words, Path::new("/w/here"), env)?;
            let rest: Vec<_> = rest.iter().map(|w| w.to_string_lossy()).collect();
            Some(format!("{}: {}", folder.display().to_string().replace('\\', "/"), rest.join(" ")))
        };
        for (script, want) in [
            ("cd /a/b && cargo test", "/a/b: bash -c cargo test"),
            ("cd sub; make", "/w/here/sub: bash -c make"),
            ("cd ../x&&make", "/w/x: bash -c make"),
            ("cd '/a b' && make", "/a b: bash -c make"),
            ("cd \"/a b\" && make", "/a b: bash -c make"),
            ("cd ~/x && make", "/home/me/x: bash -c make"),
            ("cd /a && cd b && make", "/a/b: bash -c make"),
        ] {
            assert_eq!(of(&["bash", "-c", script], &env).as_deref(), Some(want), "{script}");
        }
        assert_eq!(of(&["/bin/sh", "-ec", "cd /a && b"], &env).as_deref(), Some("/a: /bin/sh -ec b"));
        assert_eq!(of(&["git", "-C", "../x", "gc"], &env).as_deref(), Some("/w/here/../x: git gc"));
        for script in [
            "cargo test",
            "cd $X && make",
            "cd \"$X\" && make",
            "cd a* && make",
            "cd a\\ b && make",
            "cd 'a'b && make",
            "cd - && make",
            "cd ~you && make",
            "cd /a || make",
            "cd /a | make",
            "cd /a & make",
            "cd && make",
            "cdx /a && make",
            "cd /a",
        ] {
            assert_eq!(of(&["bash", "-c", script], &env), None, "{script}");
        }
        for words in [["bash", "-o", "cd /a && b"], ["env", "-c", "cd /a && b"], ["bash", "x", "cd /a && b"]] {
            assert_eq!(of(&words, &env), None);
        }
        let cdpath = |n: &str| (n == "CDPATH").then(|| "/other".to_string());
        assert_eq!(of(&["sh", "-c", "cd sub && make"], &cdpath), None);
        assert_eq!(of(&["sh", "-c", "cd ./sub && make"], &cdpath).as_deref(), Some("/w/here/sub: sh -c make"));
    }

    #[test]
    fn words_for_the_shell() {
        assert_eq!(quoted("a/b-1"), "a/b-1");
        assert_eq!(quoted("it's\x1b[31m"), "'it'\\''s'");
        assert_eq!(quoted(""), "''");
    }

    #[cfg(unix)]
    #[test]
    fn git_has_a_time_limit() {
        let begin = Instant::now();
        let e = limited(Command::new("sleep").arg("600"), begin + Duration::from_millis(50)).unwrap_err();
        assert!(e.contains("too long"), "{e}");
        assert!(begin.elapsed() < Duration::from_secs(60));
    }
}
