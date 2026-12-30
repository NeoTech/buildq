//! `buildq cluster service`: start `buildq cluster serve` with the system.
//!
//! Without a word more it only shows what it would do: the file, its text and the
//! commands. `--install` does exactly that, `--remove` takes it away again.
//! Each system has its own way: a user unit of systemd, an agent of launchd, a
//! task of the Windows scheduler. None needs the rights of an administrator.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::config::{environment, Config};
use crate::sys;

const NAME: &str = "buildq-cluster";
const LABEL: &str = "io.github.neotech.buildq-cluster";

/// What an installation does, in its order.
#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    /// A file to write, and its text.
    file: Option<(PathBuf, String)>,
    install: Vec<Vec<String>>,
    remove: Vec<Vec<String>>,
    notes: Vec<String>,
}

/// What this machine tells the plan.
pub struct Here<'a> {
    pub system: &'a str,
    /// The program, with its whole path.
    pub program: &'a Path,
    pub home: &'a Path,
    pub config_home: &'a Path,
    /// A service gets a short PATH from the system. The builds of guests need the
    /// one that finds cargo and the other tools.
    pub path: &'a str,
    /// The number of the user, for launchd.
    pub user: &'a str,
}

fn words(line: &[&str]) -> Vec<String> {
    line.iter().map(|w| w.to_string()).collect()
}

/// For the text of a plist.
fn xml(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

pub fn plan(here: &Here) -> Result<Plan, String> {
    let program = here.program.display().to_string();
    match here.system {
        "linux" => {
            let unit = format!("{NAME}.service");
            // systemd reads `%` as a sign of its own, and a line ends the value.
            if program.contains(['\n', '"']) || here.path.contains(['\n', '"']) {
                return Err("the path of buildq or the PATH has a quote or a line end: write the unit by hand".into());
            }
            let text = format!(
                "[Unit]\nDescription=buildq cluster: help the other machines with their builds\n\
                 After=network-online.target\n\n[Service]\nExecStart=\"{}\" cluster serve\n\
                 Environment=\"PATH={}\"\nRestart=on-failure\nRestartSec=10\n\n[Install]\nWantedBy=default.target\n",
                program.replace('%', "%%"),
                here.path.replace('%', "%%"),
            );
            Ok(Plan {
                file: Some((here.config_home.join("systemd").join("user").join(&unit), text)),
                install: vec![
                    words(&["systemctl", "--user", "daemon-reload"]),
                    words(&["systemctl", "--user", "enable", "--now", &unit]),
                ],
                remove: vec![
                    words(&["systemctl", "--user", "disable", "--now", &unit]),
                    words(&["systemctl", "--user", "daemon-reload"]),
                ],
                notes: vec![
                    "It runs while you are logged in. To let it run from the start of the machine: \
                     loginctl enable-linger"
                        .into(),
                    format!("Its messages: journalctl --user -u {unit}"),
                ],
            })
        }
        "macos" => {
            let file = here.home.join("Library").join("LaunchAgents").join(format!("{LABEL}.plist"));
            let log = here.home.join("Library").join("Logs").join(format!("{NAME}.log"));
            let text = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
                 \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n  \
                 <key>Label</key><string>{LABEL}</string>\n  <key>ProgramArguments</key>\n  <array>\n    \
                 <string>{}</string>\n    <string>cluster</string>\n    <string>serve</string>\n  </array>\n  \
                 <key>EnvironmentVariables</key>\n  <dict><key>PATH</key><string>{}</string></dict>\n  \
                 <key>RunAtLoad</key><true/>\n  <key>KeepAlive</key><true/>\n  \
                 <key>StandardErrorPath</key><string>{}</string>\n</dict>\n</plist>\n",
                xml(&program),
                xml(here.path),
                xml(&log.display().to_string()),
            );
            let domain = format!("gui/{}", here.user);
            Ok(Plan {
                install: vec![words(&["launchctl", "bootstrap", &domain, &file.display().to_string()])],
                remove: vec![words(&["launchctl", "bootout", &format!("{domain}/{LABEL}")])],
                notes: vec![
                    "It runs while you are logged in.".into(),
                    format!("Its messages: {}", log.display()),
                    "macOS asks once if buildq may accept connections from the network.".into(),
                ],
                file: Some((file, text)),
            })
        }
        "windows" => {
            if program.contains('"') {
                return Err("the path of buildq has a quote: make the task by hand".into());
            }
            let run = format!("\"{program}\" cluster serve");
            Ok(Plan {
                file: None,
                install: vec![
                    words(&["schtasks", "/Create", "/TN", NAME, "/TR", &run, "/SC", "ONLOGON", "/RL", "LIMITED", "/F"]),
                    words(&["schtasks", "/Run", "/TN", NAME]),
                ],
                remove: vec![
                    words(&["schtasks", "/End", "/TN", NAME]),
                    words(&["schtasks", "/Delete", "/TN", NAME, "/F"]),
                ],
                notes: vec![
                    "It runs while you are logged in, with your PATH of that moment.".into(),
                    "Windows asks once if buildq may accept connections from the network.".into(),
                ],
            })
        }
        other => Err(format!("no service for the system `{other}`")),
    }
}

fn show(line: &[String]) -> String {
    let quoted: Vec<String> =
        line.iter().map(|w| if w.contains([' ', '"']) { format!("'{w}'") } else { w.clone() }).collect();
    format!("    {}\n", quoted.join(" "))
}

impl Plan {
    fn text(&self) -> String {
        let mut out =
            String::from("To start `buildq cluster serve` with the system, `buildq cluster service --install` ");
        match &self.file {
            Some((file, text)) => {
                out += &format!("writes the file\n\n    {}\n\nwith this text:\n\n", file.display());
                out += &text.lines().map(|l| format!("    {l}\n")).collect::<String>();
                out += "\nand runs:\n\n";
            }
            None => out += "runs:\n\n",
        }
        out += &self.install.iter().map(|l| show(l)).collect::<String>();
        out += "\n`buildq cluster service --remove` runs:\n\n";
        out += &self.remove.iter().map(|l| show(l)).collect::<String>();
        if let Some((file, _)) = &self.file {
            out += &format!("\nand removes the file {}.\n", file.display());
        }
        out += &self.notes.iter().map(|n| format!("\n{n}")).collect::<String>();
        out + "\n\nNothing was changed.\n"
    }
}

fn run(line: &[String], must: bool) -> Result<(), String> {
    let (program, args) = line.split_first().ok_or("an empty command")?;
    let shown = show(line).trim().to_string();
    let mut c = Command::new(program);
    c.args(args).stdin(Stdio::null());
    match sys::patient(|| c.status()) {
        Ok(status) if status.success() || !must => Ok(()),
        Ok(status) => Err(format!("`{shown}` failed ({status})")),
        Err(e) if !must => {
            let _ = e;
            Ok(())
        }
        Err(e) => Err(format!("cannot run `{shown}`: {e}")),
    }
}

/// `buildq cluster service [--install | --remove]`: the text to print.
pub fn command(cfg: &Config, words: &[&str]) -> Result<String, String> {
    let program = std::env::current_exe().map_err(|e| format!("cannot find buildq: {e}"))?;
    let home = sys::home(&environment).ok_or("the home folder is not known")?;
    let config_home = sys::config_home(&environment).ok_or("the folder for settings is not known")?;
    let user = Command::new("id").arg("-u").stdin(Stdio::null()).output();
    let user = user.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    let path = std::env::var("PATH").unwrap_or_default();
    let here = Here {
        system: std::env::consts::OS,
        program: &program,
        home: &home,
        config_home: &config_home,
        path: &path,
        user: &user,
    };
    let plan = plan(&here)?;
    match words {
        [] => Ok(plan.text()),
        ["--install"] => {
            if !super::is_on(cfg) {
                return Err(
                    "this machine is in no cluster yet: first `buildq cluster new` or `buildq cluster join`".into()
                );
            }
            if let Some((file, text)) = &plan.file {
                let fail = |e: std::io::Error| format!("cannot write {}: {e}", file.display());
                if let Some(folder) = file.parent() {
                    std::fs::create_dir_all(folder).map_err(fail)?;
                }
                std::fs::write(file, text).map_err(fail)?;
            }
            for line in &plan.install {
                run(line, true)?;
            }
            Ok(format!(
                "`buildq cluster serve` starts with the system now. `buildq cluster` shows the machines.\n{}\n",
                plan.notes.join("\n")
            ))
        }
        ["--remove"] => {
            // A part that is gone already is no mistake.
            for line in &plan.remove {
                run(line, false)?;
            }
            if let Some((file, _)) = &plan.file {
                match std::fs::remove_file(file) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                        return Err(format!("cannot remove {}: {e}", file.display()));
                    }
                    _ => {}
                }
            }
            Ok("`buildq cluster serve` does not start with the system any more.\n".into())
        }
        _ => Err("use `buildq cluster service`, and then `--install` or `--remove`".into()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn here<'a>(system: &'a str, program: &'a str) -> Here<'a> {
        Here {
            system,
            program: Path::new(program),
            home: Path::new("/home/me"),
            config_home: Path::new("/home/me/.config"),
            path: "/home/me/.cargo/bin:/usr/bin",
            user: "501",
        }
    }

    #[test]
    fn a_unit_for_systemd() {
        let p = plan(&here("linux", "/home/me/my bin/buildq")).unwrap();
        let (file, text) = p.file.as_ref().unwrap();
        assert_eq!(file, Path::new("/home/me/.config/systemd/user/buildq-cluster.service"));
        assert!(text.contains("ExecStart=\"/home/me/my bin/buildq\" cluster serve\n"), "{text}");
        assert!(text.contains("Environment=\"PATH=/home/me/.cargo/bin:/usr/bin\"\n"), "{text}");
        assert_eq!(p.install[1], ["systemctl", "--user", "enable", "--now", "buildq-cluster.service"]);
        // Showing it names every step, and says that nothing happened.
        let shown = p.text();
        for part in [
            "buildq-cluster.service",
            "    ExecStart=",
            "systemctl --user daemon-reload",
            "--remove",
            "enable-linger",
            "Nothing was changed.",
        ] {
            assert!(shown.contains(part), "{part}: {shown}");
        }
        assert!(plan(&here("linux", "/odd\"name/buildq")).is_err());
        assert!(plan(&here("linux", "/100%/buildq")).unwrap().file.unwrap().1.contains("\"/100%%/buildq\""));
    }

    #[test]
    fn an_agent_for_launchd_and_a_task_for_windows() {
        let p = plan(&here("macos", "/Users/me/a&b/buildq")).unwrap();
        let (file, text) = p.file.as_ref().unwrap();
        assert_eq!(file, Path::new("/home/me/Library/LaunchAgents/io.github.neotech.buildq-cluster.plist"));
        assert!(
            text.contains("<string>/Users/me/a&amp;b/buildq</string>") && text.contains("<key>KeepAlive</key><true/>")
        );
        assert_eq!(p.install[0][..3], ["launchctl", "bootstrap", "gui/501"]);
        assert_eq!(p.remove[0][2], "gui/501/io.github.neotech.buildq-cluster");

        let p = plan(&here("windows", "C:\\Program Files\\buildq.exe")).unwrap();
        assert_eq!(p.file, None);
        assert_eq!(p.install[0][5], "\"C:\\Program Files\\buildq.exe\" cluster serve");
        assert!(p.text().contains("schtasks /Create /TN buildq-cluster"));
        assert!(plan(&here("plan9", "/bin/buildq")).is_err());
    }
}
