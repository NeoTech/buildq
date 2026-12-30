//! A build in a container, for code that you do not trust: `buildq --box COMMIT`.
//!
//! The command of such a build is buildq itself (see `enter`). It copies the one
//! commit out of the repository and starts the container. So the queue, the
//! signals and the end work as for any other build. Only the container is not a
//! child of ours: who ends the build must remove it by its name.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::config::{environment, Config, Machine};
use crate::state::key_hash;
use crate::sys::{self, Exit};
use crate::{run, say};

const ENTER: &str = "__buildq-box";
/// Finds the containers of a box folder, also after a crash.
const LABEL: &str = "buildq.box";

/// What the user asked for, checked.
#[derive(Debug)]
pub struct Boxed {
    repository: PathBuf,
    commit: String,
    clean: bool,
    /// The folder of this box below `box_dir`.
    name: String,
    program: String,
    container: String,
}

impl Boxed {
    /// Looks at everything that can be wrong before the build waits in the queue.
    pub fn new(cfg: &Config, commit: &str, clean: bool, key: Option<&str>) -> Result<Boxed, String> {
        if sys::box_limits().is_none() {
            return Err("--box works only on Linux".into());
        }
        if cfg.box_image.is_none() {
            return Err("--box needs the name of an image: set box_image in the config file (see README.md)".into());
        }
        if cfg.box_dir.to_string_lossy().contains(':') {
            return Err(format!("box_dir must not have a `:` in its name: {}", cfg.box_dir.display()));
        }
        let repository = PathBuf::from(git(&["rev-parse", "--show-toplevel"])?);
        let wanted = format!("{commit}^{{commit}}");
        let commit = git(&["rev-parse", "--verify", "--quiet", "--end-of-options", &wanted])
            .map_err(|_| format!("--box: no commit `{commit}` in {}", repository.display()))?;
        let name = folder_name(key.unwrap_or(&repository.to_string_lossy()));
        let container = format!("buildq-box-{}", std::process::id());
        Ok(Boxed { repository, commit, clean, name, program: cfg.box_program.clone(), container })
    }

    /// Two builds in one box would change each other's files.
    pub fn key(&self) -> &str {
        &self.name
    }

    /// For people: in front of the command.
    pub fn label(&self) -> String {
        format!("box {}: ", self.commit.get(..10).unwrap_or(&self.commit))
    }

    /// The command that `enter` understands.
    pub fn command(&self, command: &[OsString]) -> Vec<OsString> {
        let clean = if self.clean { "clean" } else { "warm" };
        let own =
            [&format!("/proc/{}/exe", std::process::id()), ENTER, &self.commit, &self.container, &self.name, clean]
                .map(OsString::from);
        let folder = self.repository.clone().into_os_string();
        own.into_iter().chain([folder]).chain(command.iter().cloned()).collect()
    }

    /// Nothing runs on after this. It may be gone already.
    pub fn remove(&self) {
        let _ = quiet(&self.program, &["rm", "--force", &self.container]);
    }

    /// Lets the container go on. True when it does, or when there is none.
    pub fn goes_on(&self) -> bool {
        if self.state().as_deref() == Some("paused") {
            let _ = quiet(&self.program, &["unpause", &self.container]);
            return self.state().as_deref() != Some("paused");
        }
        true
    }

    /// Lets the container stand still. True when it does, or when there is none.
    pub fn stands_still(&self) -> bool {
        if self.state().as_deref() == Some("running") {
            let _ = quiet(&self.program, &["pause", &self.container]);
            return false;
        }
        true
    }

    fn state(&self) -> Option<String> {
        quiet(&self.program, &["inspect", "--format", "{{.State.Status}}", &self.container])
    }
}

fn git(args: &[&str]) -> Result<String, String> {
    let out = Command::new("git").args(args).stdin(Stdio::null()).output().map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        return Err(format!("git: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end_matches('\n').to_string())
}

/// What a command writes, if it ends well.
fn quiet(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).stdin(Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// A name for a folder that people can read, and that is a different one for each key.
pub fn folder_name(key: &str) -> String {
    let plain: String =
        key.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect::<String>();
    let end = plain.get(plain.len().saturating_sub(40)..).unwrap_or_default().trim_start_matches(['_', '-']);
    format!("{end}-{:08x}", key_hash(key))
}

// ---- inside the build ------------------------------------------------------------

/// buildq started by itself: get the files and run the container.
pub fn enter(args: &[OsString]) -> Option<Result<Exit, String>> {
    let (_, rest) = args.split_first().filter(|(a, _)| *a == ENTER)?;
    let [commit, container, name, clean, repository, command @ ..] = rest else {
        return Some(Err("--box: a wrong start".into()));
    };
    Some((|| {
        let cfg = Config::load(&environment, &Machine::here())?;
        let folder = cfg.box_dir.join(name);
        // Only then can no other build use this box.
        let _lock = prepare(&cfg, &folder, Path::new(repository), commit, clean == "clean")?;
        say(&format!("box {}, commit {}", folder.display(), commit.to_string_lossy()));
        let mut c = Command::new(&cfg.box_program);
        c.args(arguments(&cfg, &folder, &container.to_string_lossy(), &environment)?).args(command);
        let ended = c.stdin(Stdio::null()).status().map_err(|e| format!("cannot run {}: {e}", cfg.box_program))?;
        Ok(Exit::with(ended.code().unwrap_or(run::FAILED)))
    })())
}

/// The commit in `src`, and nothing that still runs in this box.
fn prepare(
    cfg: &Config,
    folder: &Path,
    repository: &Path,
    commit: &OsStr,
    clean: bool,
) -> Result<sys::LockFile, String> {
    let fail = |what: &str, e: io::Error| format!("box {}: {what}: {e}", folder.display());
    let [src, target, home, new] = ["src", "target", "home", "new"].map(|n| folder.join(n));
    sys::private_folder(folder).map_err(|e| fail("cannot make the folder", e))?;
    let lock = sys::open_shared(&folder.join("lock")).map_err(|e| fail("lock", e))?;
    let mut told = false;
    while !sys::try_lock(&lock, 0).map_err(|e| fail("lock", e))? {
        if !told {
            told = true;
            say("waiting: another build uses this box");
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    // One that a crash left behind could still write into `src`.
    let label = format!("label={LABEL}={}", folder.display());
    let left = quiet(&cfg.box_program, &["ps", "--all", "--quiet", "--filter", &label])
        .ok_or_else(|| format!("{} does not answer; does it run, and may you use it?", cfg.box_program))?;
    for id in left.split_whitespace() {
        quiet(&cfg.box_program, &["rm", "--force", id]).ok_or("cannot remove the last container of this box")?;
    }
    let old: &[&Path] = if clean { &[&src, &target, &home, &new] } else { &[&new] };
    for dir in old {
        remove(dir).map_err(|e| fail("cannot empty it", e))?;
    }
    for dir in [&src, &target, &home, &new] {
        sys::private_folder(dir).map_err(|e| fail("cannot make the folder", e))?;
    }
    unpack(repository, commit, &new)?;
    renew(&new, &src).map_err(|e| fail("cannot copy the files", e))?;
    remove(&new).map_err(|e| fail("cannot empty it", e))?;
    // Some programs ask git which files are ignored. An empty repository can say it.
    let init = Command::new("git").args(["init", "--quiet", "--template="]).arg(&src).stdin(Stdio::null()).status();
    if !init.is_ok_and(|s| s.success()) {
        return Err("git init failed".into());
    }
    Ok(lock)
}

/// `git archive | tar`: only the files of the commit, with the time of now. With
/// the time of the commit, cargo could take an old build for the right one.
fn unpack(repository: &Path, commit: &OsStr, to: &Path) -> Result<(), String> {
    let mut archive = Command::new("git")
        .arg("-C")
        .arg(repository)
        .args(["archive", "--format=tar"])
        .arg(commit)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("git: {e}"))?;
    let files = archive.stdout.take().ok_or("git: no output")?;
    let unpacked = Command::new("tar").args(["-x", "-m", "-C"]).arg(to).stdin(files).status();
    let packed = archive.wait().map_err(|e| format!("git: {e}"))?;
    if !unpacked.map_err(|e| format!("tar: {e}"))?.success() || !packed.success() {
        return Err("cannot copy the files of the commit".into());
    }
    Ok(())
}

/// Remove it, whatever it is. Never follows a link.
fn remove(p: &Path) -> io::Result<()> {
    match fs::symlink_metadata(p) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
        Ok(m) if m.is_dir() => fs::remove_dir_all(p),
        Ok(_) => fs::remove_file(p),
    }
}

/// Make `old` the same as `new`, which loses its files. What has not changed stays
/// with its time, so that a warm build does not begin again. The last build could
/// write into `old`: so look at what is there before each step, and follow no link.
fn renew(new: &Path, old: &Path) -> io::Result<()> {
    for entry in fs::read_dir(old)? {
        let name = entry?.file_name();
        if fs::symlink_metadata(new.join(&name)).is_err() {
            remove(&old.join(&name))?;
        }
    }
    for entry in fs::read_dir(new)? {
        let from = entry?.path();
        let Some(name) = from.file_name() else { continue };
        let to = old.join(name);
        let kind = fs::symlink_metadata(&from)?;
        let there = fs::symlink_metadata(&to).ok();
        if kind.is_dir() && there.as_ref().is_some_and(|t| t.is_dir()) {
            renew(&from, &to)?;
        } else if !there.is_some_and(|t| same(&from, &kind, &to, &t).unwrap_or(false)) {
            remove(&to)?;
            fs::rename(&from, &to)?;
        }
    }
    Ok(())
}

fn same(a: &Path, of_a: &fs::Metadata, b: &Path, of_b: &fs::Metadata) -> io::Result<bool> {
    if of_a.file_type() != of_b.file_type() || of_a.permissions() != of_b.permissions() {
        return Ok(false);
    }
    if of_a.is_symlink() {
        return Ok(fs::read_link(a)? == fs::read_link(b)?);
    }
    if !of_a.is_file() || of_a.len() != of_b.len() {
        return Ok(false);
    }
    let (mut a, mut b) = (fs::File::open(a)?, fs::File::open(b)?);
    let (mut x, mut y) = (Vec::new(), Vec::new());
    loop {
        x.clear();
        y.clear();
        (&mut a).take(1 << 20).read_to_end(&mut x)?;
        (&mut b).take(1 << 20).read_to_end(&mut y)?;
        if x != y {
            return Ok(false);
        }
        if x.is_empty() {
            return Ok(true);
        }
    }
}

/// Everything between `docker` and the command.
fn arguments(
    cfg: &Config,
    folder: &Path,
    container: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<String>, String> {
    let image = cfg.box_image.as_deref().ok_or("box_image is not set")?;
    let mut a: Vec<String> =
        ["run", "--rm", "--init", "--pull=never", "--network=none", "--cap-drop=ALL"].map(String::from).into();
    a.push("--security-opt=no-new-privileges".into());
    a.push("--pids-limit=4096".into());
    a.push(format!("--name={container}"));
    a.push(format!("--label={LABEL}={}", folder.display()));
    a.extend(sys::box_limits().unwrap_or_default());
    // Docker counts 1024 as normal, systemd 100.
    a.push(format!("--cpu-shares={}", (u64::from(cfg.cpu_weight) * 1024 / 100).max(2)));
    if let Some(max) = cfg.memory_max {
        a.push(format!("--memory={max}"));
        if let Some(swap) = cfg.swap_max {
            a.push(format!("--memory-swap={}", max.saturating_add(swap)));
        }
    }
    for dir in ["src", "target", "home"] {
        a.push(format!("--volume={}:/box/{dir}", folder.join(dir).display()));
    }
    for var in ["HOME=/box/home", "CARGO_TARGET_DIR=/box/target", "CARGO_NET_OFFLINE=true"] {
        a.push(format!("--env={var}"));
    }
    // The threads of the pool come through a named pipe.
    for name in ["CARGO_MAKEFLAGS", "MAKEFLAGS"] {
        let Some(flags) = env(name) else { continue };
        let Some(pipe) = flags.split_whitespace().find_map(|w| w.strip_prefix("--jobserver-auth=fifo:")) else {
            continue;
        };
        let volume = format!("--volume={pipe}:{pipe}");
        if !a.contains(&volume) {
            a.push(volume);
        }
        a.push(format!("--env={name}={flags}"));
    }
    a.push("--workdir=/box/src".into());
    a.extend(cfg.box_args.split_whitespace().map(String::from));
    a.push(image.into());
    Ok(a)
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn lab(name: &str) -> [PathBuf; 3] {
        let dir = std::env::temp_dir().join(format!("buildq-box-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        ["new", "old", "outside"].map(|n| {
            fs::create_dir_all(dir.join(n)).unwrap();
            dir.join(n)
        })
    }

    #[test]
    fn a_link_of_the_last_build_leads_nowhere() {
        let [new, old, outside] = lab("links");
        fs::write(outside.join("precious"), "mine").unwrap();
        fs::create_dir(new.join("dir")).unwrap();
        fs::write(new.join("dir/precious"), "theirs").unwrap();
        fs::write(new.join("file"), "theirs").unwrap();
        symlink(&outside, old.join("dir")).unwrap();
        symlink(outside.join("precious"), old.join("file")).unwrap();
        symlink(&outside, old.join("extra")).unwrap();
        renew(&new, &old).unwrap();
        assert_eq!(fs::read_to_string(outside.join("precious")).unwrap(), "mine");
        assert_eq!(fs::read_to_string(old.join("dir/precious")).unwrap(), "theirs");
        assert!(fs::symlink_metadata(old.join("dir")).unwrap().is_dir());
        assert!(fs::symlink_metadata(old.join("file")).unwrap().is_file());
        assert!(fs::symlink_metadata(old.join("extra")).is_err());
        fs::remove_dir_all(new.parent().unwrap()).unwrap();
    }

    #[test]
    fn only_what_changed_is_new() {
        let [new, old, _] = lab("same");
        for (name, text) in [("same", "a"), ("text", "b"), ("mode", "c")] {
            fs::write(old.join(name), text).unwrap();
            fs::write(new.join(name), text).unwrap();
        }
        fs::write(new.join("text"), "B").unwrap();
        fs::set_permissions(new.join("mode"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(old.join("gone"), "").unwrap();
        let time = |n: &str| fs::metadata(old.join(n)).unwrap().modified().unwrap();
        let before = time("same");
        renew(&new, &old).unwrap();
        assert_eq!(time("same"), before);
        // What stayed was not moved.
        assert!(new.join("same").exists() && !new.join("text").exists() && !new.join("mode").exists());
        assert_eq!(fs::read_to_string(old.join("text")).unwrap(), "B");
        assert_eq!(fs::metadata(old.join("mode")).unwrap().permissions().mode() & 0o777, 0o755);
        assert!(!old.join("gone").exists());
        fs::remove_dir_all(new.parent().unwrap()).unwrap();
    }

    #[test]
    fn each_key_has_its_own_folder() {
        assert_ne!(folder_name("a/b"), folder_name("a_b"));
        assert!(folder_name("/home/me/project").starts_with("home_me_project-"));
        assert!(!folder_name("../..").contains('.'));
        assert!(folder_name(&"ä/".repeat(100)).len() < 60);
    }
}
