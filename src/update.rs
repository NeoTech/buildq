//! `buildq self-update`: puts the newest release in the place of this program.
//!
//! The releases are public, so the `curl` of the system is enough. The new file is
//! downloaded beside this program, compared with the checksum of the release, and
//! started once. Only then it takes the place, in one step. Builds that run or wait
//! go on with the old program.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest, Sha256};

const REPO: &str = env!("CARGO_PKG_REPOSITORY");
const HERE: &str = env!("CARGO_PKG_VERSION");
const SUMS: &str = "SHA256SUMS";

/// The file of a release for this machine, as `.github/workflows/release.yml` names it.
fn file_name() -> Option<String> {
    let system = std::env::consts::OS;
    let processor = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        other => other,
    };
    let known =
        matches!((system, processor), ("linux", "x86_64" | "arm64") | ("macos", "arm64") | ("windows", "x86_64"));
    known.then(|| format!("buildq-{system}-{processor}{}", std::env::consts::EXE_SUFFIX))
}

/// Only plain versions: a release has no other ones.
fn version(text: &str) -> Option<[u64; 3]> {
    let parts: Option<Vec<u64>> = text.split('.').map(|p| p.parse().ok()).collect();
    parts?.try_into().ok()
}

/// The version in the address to which `releases/latest` leads.
fn version_in(address: &str) -> Option<&str> {
    let (_, tag) = address.trim().rsplit_once("/releases/tag/v")?;
    version(tag).map(|_| tag)
}

fn sum_of<'a>(sums: &'a str, name: &str) -> Option<&'a str> {
    sums.lines().find_map(|line| {
        let (sum, file) = line.split_once(char::is_whitespace)?;
        (file.trim_start().trim_start_matches('*') == name).then_some(sum)
    })
}

fn sha256(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

fn curl(args: &[&str]) -> Result<String, String> {
    // On Windows the one of the system: another one can come first in PATH.
    let program = match std::env::var_os("SystemRoot") {
        Some(root) if cfg!(windows) => PathBuf::from(root).join("System32").join("curl.exe"),
        _ => PathBuf::from("curl"),
    };
    let out = Command::new(program)
        .args(["--proto", "=https", "--tlsv1.2", "-fsSL", "--retry", "2", "--connect-timeout", "20"])
        .args(args)
        .output()
        .map_err(|e| format!("self-update needs the program curl: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn newest() -> Result<String, String> {
    let address = format!("{REPO}/releases/latest");
    let text = curl(&["--head", "--write-out", "\n%{url_effective}", &address])?;
    let last = text.lines().last().unwrap_or_default();
    version_in(last).map(String::from).ok_or_else(|| format!("no release at {REPO}/releases"))
}

/// A private folder beside the program, so that the last step is only a new name.
struct Folder(PathBuf);

impl Folder {
    fn beside(program: &Path) -> Result<Folder, String> {
        let parent = program.parent().ok_or("this program is in no folder")?;
        let path = parent.join(format!(".buildq-update-{}", std::process::id()));
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut new = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut new, 0o700);
        new.create(&path).map_err(|e| format!("cannot write in {}: {e}", parent.display()))?;
        Ok(Folder(path))
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Checks the downloaded file and puts it in the place of `program`.
fn put(new: &Path, sum: &str, version: &str, program: &Path) -> Result<(), String> {
    let data = fs::read(new).map_err(|e| format!("cannot read the new program: {e}"))?;
    if !sha256(&data).eq_ignore_ascii_case(sum) {
        return Err("the checksum of the new program is wrong; nothing was changed".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(new, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    }
    let out = Command::new(new)
        .arg("--version")
        .output()
        .map_err(|e| format!("the new program does not start here ({e}); nothing was changed"))?;
    if !out.status.success() || String::from_utf8_lossy(&out.stdout).trim() != format!("buildq {version}") {
        return Err(format!("the new program does not say that it is {version}; nothing was changed"));
    }
    replace(new, program).map_err(|e| format!("cannot replace {}: {e}", program.display()))
}

#[cfg(not(windows))]
fn replace(new: &Path, program: &Path) -> io::Result<()> {
    fs::rename(new, program)
}

/// Windows does not replace a program that runs, but it lets it have a new name.
#[cfg(windows)]
fn replace(new: &Path, program: &Path) -> io::Result<()> {
    let old = |n: u32| program.with_extension(format!("old{n}.exe"));
    // Free again as soon as the last build with that old program is over.
    for n in 0..16 {
        let _ = fs::remove_file(old(n));
    }
    let free = (0..16).map(old).find(|f| !f.exists());
    let old = free.ok_or_else(|| io::Error::other("too many old versions still run"))?;
    fs::rename(program, &old)?;
    fs::rename(new, program).inspect_err(|_| {
        let _ = fs::rename(&old, program);
    })
}

pub fn update(only_check: bool) -> Result<String, String> {
    let newest = newest()?;
    if version(HERE) >= version(&newest) {
        return Ok(format!("buildq {HERE} is up to date (newest release: {newest})\n"));
    }
    if only_check {
        return Ok(format!("buildq {newest} is there, this is {HERE}. To install it: buildq self-update\n"));
    }
    let name = file_name().ok_or("the releases have no program for this system; README.md says how to build it")?;
    let program = std::env::current_exe().map_err(|e| format!("cannot find this program: {e}"))?;
    // The file, not a link to it. On Windows the result is a form that curl does not know.
    let program = if cfg!(windows) { program } else { fs::canonicalize(&program).map_err(|e| e.to_string())? };
    let folder = Folder::beside(&program)?;
    crate::say(&format!("downloading {newest}"));
    let from = format!("{REPO}/releases/download/v{newest}");
    let sums = curl(&[&format!("{from}/{SUMS}")])?;
    let sum = sum_of(&sums, &name).ok_or_else(|| format!("the release has no checksum for {name}"))?;
    let new = folder.0.join(&name);
    let to = new.to_str().ok_or("the folder of this program has a name that is not UTF-8")?;
    curl(&["--output", to, &format!("{from}/{name}")])?;
    put(&new, sum, &newest, &program)?;
    Ok(format!(
        "{} is now {newest}, it was {HERE}. Builds that run or wait go on with the old one.\n",
        program.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert!(version("0.10.0") > version("0.9.9"));
        assert!(version("1.0.0") > version("0.99.99"));
        for bad in ["", "1.0", "1.0.0.0", "1.0.0-rc1", "1.0.x"] {
            assert_eq!(version(bad), None, "{bad}");
        }
        assert!(version(HERE).is_some());
    }

    #[test]
    fn the_address_of_the_newest_release() {
        let at = |end: &str| format!("https://github.com/o/r/releases{end}\n");
        assert_eq!(version_in(&at("/tag/v1.2.3")), Some("1.2.3"));
        assert_eq!(version_in(&at("")), None);
        assert_eq!(version_in(&at("/tag/v1.2.3/../x")), None);
    }

    #[test]
    fn checksums() {
        let sums = "aa  buildq-linux-x86_64\nbb *buildq-windows-x86_64.exe\n";
        assert_eq!(sum_of(sums, "buildq-linux-x86_64"), Some("aa"));
        assert_eq!(sum_of(sums, "buildq-windows-x86_64.exe"), Some("bb"));
        assert_eq!(sum_of(sums, "linux-x86_64"), None);
        assert_eq!(sha256(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    /// A program that is not the right one never takes the place of the old one.
    #[cfg(unix)]
    #[test]
    fn puts_only_the_right_program() -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!("buildq-put-{}", std::process::id()));
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let folder = Folder(dir);
        let (new, program) = (folder.0.join("new"), folder.0.join("buildq"));
        let text = "#!/bin/sh\necho buildq 9.8.7\n";
        // Another process writes it: a file that this one has open cannot be started.
        let write = |file: &Path, text: &str| {
            Command::new("sh").args(["-c", "printf %s \"$1\" > \"$2\"", "sh", text]).arg(file).status()
        };
        write(&program, "old").map_err(|e| e.to_string())?;
        write(&new, text).map_err(|e| e.to_string())?;
        let sum = sha256(text.as_bytes());
        let now = || fs::read_to_string(&program).unwrap_or_default();

        assert!(put(&new, "00", "9.8.7", &program).is_err_and(|e| e.contains("checksum")));
        assert_eq!(now(), "old");
        assert!(put(&new, &sum, "9.8.8", &program).is_err_and(|e| e.contains("9.8.8")));
        assert_eq!(now(), "old");
        put(&new, &sum, "9.8.7", &program)?;
        assert_eq!(now(), text);
        assert!(!new.exists());
        Ok(())
    }
}
