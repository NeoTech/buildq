//! buildq: run several builds on one Linux machine without letting them fight
//! for the processor and the memory. See README.md and DESIGN.md.

#[cfg(target_os = "linux")]
mod brake;
#[cfg(target_os = "linux")]
mod config;
#[cfg(target_os = "linux")]
mod log;
#[cfg(all(target_os = "linux", feature = "tui"))]
mod panel;
#[cfg(target_os = "linux")]
mod pool;
#[cfg(target_os = "linux")]
mod run;
#[cfg(target_os = "linux")]
mod settings;
#[cfg(target_os = "linux")]
#[cfg_attr(not(feature = "tui"), allow(dead_code))]
mod snapshot;
#[cfg(target_os = "linux")]
mod state;
#[cfg(target_os = "linux")]
mod status;
#[cfg(target_os = "linux")]
mod sys;
#[cfg(all(target_os = "linux", feature = "tui"))]
mod top;

use std::io::Write;

/// One line for the user on stderr. A closed stderr is no reason to stop.
fn say(text: &str) {
    let _ = std::io::stderr().write_all(format!("buildq: {text}\n").as_bytes());
}

#[cfg(not(target_os = "linux"))]
fn main() {
    say("this program works on Linux only");
    std::process::exit(125);
}

#[cfg(target_os = "linux")]
fn main() {
    let exit = match cli::start(std::env::args_os().skip(1).collect()) {
        Ok(exit) => exit,
        Err(e) => {
            say(&e);
            sys::Exit::Code(run::FAILED)
        }
    };
    sys::end_like(exit)
}

#[cfg(target_os = "linux")]
mod cli {
    use std::ffi::OsString;
    use std::io::Write;

    use crate::config::{environment, Config, Machine};
    use crate::run::{self, Job};
    use crate::{settings, status, sys};

    const HELP: &str = "\
Run builds so that they share the processor and the memory.

  buildq [--first] [--key NAME] [--] COMMAND...
  buildq --status
  buildq top [--once]
  buildq set [NAME VALUE]

  --first       go before the other waiting builds
  --key NAME    never run two builds with the same NAME at the same time
  --status      show the running and the waiting builds
  top           watch all builds live; --once prints one picture and ends
  set           show the settings, or change one in the config file
  --version     show the version

Example: buildq cargo test
To run a program with the name `top` or `set`: buildq -- top
";

    #[derive(Debug, PartialEq)]
    enum Ask {
        Print(String),
        Status,
        Top { once: bool },
        Set(Option<(String, String)>),
        Run { first: bool, key: Option<String>, command: Vec<OsString> },
    }

    pub fn start(args: Vec<OsString>) -> Result<sys::Exit, String> {
        if let Some((_, rest)) = args.split_first().filter(|(a, _)| *a == run::EXEC_ARG) {
            return Ok(run::exec_helper(rest));
        }
        let ask = parse(args)?;
        if let Ask::Print(text) = ask {
            return Ok(print(&text));
        }
        let machine = Machine::here();
        if let Ask::Run { first, key, command } = ask {
            let cfg = Config::load(&environment, &machine)?;
            for n in &cfg.notes {
                crate::say(n);
            }
            return run::run(&cfg, &Job { first, key, command });
        }
        // The views also work when the file has a mistake.
        let (cfg, error) = Config::load_anyway(&environment, &machine)?;
        let error = error.as_deref();
        match ask {
            Ask::Set(None) => Ok(print(&settings::list(&cfg, error))),
            Ask::Set(Some((name, value))) => settings::set(&cfg, &name, &value).map(|t| print(&t)),
            #[cfg(feature = "tui")]
            Ask::Top { once: true } => crate::top::once(&cfg, error).map(|t| print(&t)),
            #[cfg(feature = "tui")]
            Ask::Top { once: false } => crate::top::watch(&cfg, error),
            #[cfg(not(feature = "tui"))]
            Ask::Top { .. } => Err("this buildq was built without the feature `tui`".into()),
            _ => Ok(print(&status::text(&cfg, error))),
        }
    }

    fn print(text: &str) -> sys::Exit {
        let ok = std::io::stdout().write_all(text.as_bytes()).is_ok();
        sys::Exit::Code(i32::from(!ok))
    }

    fn parse(args: Vec<OsString>) -> Result<Ask, String> {
        let (mut first, mut key) = (false, None);
        if args.first().is_some_and(|a| a == "top") {
            return match args.get(1) {
                None => Ok(Ask::Top { once: false }),
                Some(a) if a == "--once" && args.len() == 2 => Ok(Ask::Top { once: true }),
                Some(a) => Err(format!("top: unknown option {}", a.to_string_lossy())),
            };
        }
        if args.first().is_some_and(|a| a == "set") {
            let words: Option<Vec<&str>> = args.iter().skip(1).map(|a| a.to_str()).collect();
            return match words.as_deref() {
                Some([]) => Ok(Ask::Set(None)),
                Some([name, value]) => Ok(Ask::Set(Some((name.to_string(), value.to_string())))),
                _ => Err("use `buildq set NAME VALUE`, or `buildq set` for a list".into()),
            };
        }
        let mut args = args.into_iter().peekable();
        while let Some(a) = args.next_if(|a| a.as_encoded_bytes().starts_with(b"-")) {
            match a.to_str() {
                Some("--") => break,
                Some("--first") => first = true,
                Some("--key") => match args.next().and_then(|k| k.into_string().ok()) {
                    Some(k) if !k.is_empty() => key = Some(k),
                    _ => return Err("--key needs a name".into()),
                },
                Some("--status") => return Ok(Ask::Status),
                Some("--help" | "-h") => return Ok(Ask::Print(HELP.into())),
                Some("--version" | "-V") => return Ok(Ask::Print(format!("buildq {}\n", env!("CARGO_PKG_VERSION")))),
                Some(o) if o.starts_with("--key=") && o.len() > 6 => {
                    key = o.strip_prefix("--key=").map(String::from);
                }
                _ => return Err(format!("unknown option {}; try buildq --help", a.to_string_lossy())),
            }
        }
        let command: Vec<OsString> = args.collect();
        if command.is_empty() {
            return Err("no command; try buildq --help".into());
        }
        Ok(Ask::Run { first, key, command })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn p(s: &str) -> Result<Ask, String> {
            parse(s.split_whitespace().map(OsString::from).collect())
        }

        fn job(first: bool, key: Option<&str>, command: &str) -> Result<Ask, String> {
            Ok(Ask::Run {
                first,
                key: key.map(String::from),
                command: command.split_whitespace().map(OsString::from).collect(),
            })
        }

        #[test]
        fn options_end_at_the_command() {
            assert_eq!(p("cargo test --first"), job(false, None, "cargo test --first"));
            assert_eq!(p("--first --key a make"), job(true, Some("a"), "make"));
            assert_eq!(p("--key=a -- --odd"), job(false, Some("a"), "--odd"));
            assert_eq!(p("--status"), Ok(Ask::Status));
            assert_eq!(p("top"), Ok(Ask::Top { once: false }));
            assert_eq!(p("top --once"), Ok(Ask::Top { once: true }));
            assert_eq!(p("set"), Ok(Ask::Set(None)));
            assert_eq!(p("set threads 4"), Ok(Ask::Set(Some(("threads".into(), "4".into())))));
            assert_eq!(p("-- top -b"), job(false, None, "top -b"));
        }

        #[test]
        fn mistakes() {
            for bad in [
                "",
                "--first",
                "--key",
                "--key=",
                "--frist make",
                "-x",
                "--",
                "top --twice",
                "set threads",
                "set a b c",
            ] {
                assert!(p(bad).is_err(), "{bad}");
            }
        }
    }
}
