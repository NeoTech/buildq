//! buildq: run several builds on one machine without letting them fight for the
//! processor and the memory. See README.md and DESIGN.md.

mod boxed;
mod brake;
#[cfg(feature = "cluster")]
mod cluster;
mod config;
mod guard;
mod idle;
mod log;
#[cfg(feature = "tui")]
mod panel;
mod pool;
mod run;
mod settings;
#[cfg_attr(not(feature = "tui"), allow(dead_code))]
mod snapshot;
mod state;
mod status;
mod sys;
#[cfg(feature = "tui")]
mod top;
#[cfg(feature = "self-update")]
mod update;

use std::io::Write;

/// One line for the user on stderr. A closed stderr is no reason to stop.
fn say(text: &str) {
    let _ = std::io::stderr().write_all(format!("buildq: {text}\n").as_bytes());
}

fn main() {
    let exit = match cli::start(std::env::args_os().skip(1).collect()) {
        Ok(exit) => exit,
        Err(e) => {
            say(&e);
            sys::Exit::with(run::FAILED)
        }
    };
    sys::end_like(exit)
}

mod cli {
    use std::ffi::OsString;
    use std::io::Write;

    use crate::boxed::{self, Boxed};
    use crate::config::{environment, Config, Machine};
    use crate::guard;
    use crate::run::{self, Job};
    use crate::{settings, status, sys};

    const HELP: &str = "\
Run builds so that they share the processor and the memory.

  buildq [--first] [--key NAME] [--] COMMAND...
  buildq --box COMMIT [--clean] [--first] [--key NAME] [--] COMMAND...
  buildq --anywhere [--result PATH] [--first] [--key NAME] [--] COMMAND...
  buildq cluster [new | join | serve | code | leave]
  buildq --status
  buildq top [--once]
  buildq set [NAME VALUE]
  buildq self-update [--check]

  --first       go before the other waiting builds
  --key NAME    never run two builds with the same NAME at the same time
  --box COMMIT  run in a container, with the files of COMMIT and no network
  --clean       with --box: begin with an empty box
  --anywhere    run on another machine of the cluster while this one is full
  --result PATH with --anywhere: bring this file or folder back; several times
  cluster       several machines share the waiting builds: buildq cluster --help
  --status      show the running and the waiting builds
  top           watch all builds live; --once prints one picture and ends
  set           show the settings, or change one in the config file
  self-update   install the newest release; --check only looks for one
  --version     show the version

With guard_trusted in the config file, code with commits of anybody else runs only
with --box. Without it, buildq refuses the build and ends with exit code 122.

Example: buildq cargo test
To run a program with the name of one of these: buildq -- top
";

    #[derive(Debug, PartialEq)]
    enum Ask {
        Print(String),
        Status,
        Top { once: bool },
        Set(Option<(String, String)>),
        Update { check: bool },
        Cluster(Vec<String>),
        Run(Asked),
    }

    /// A build as the command line names it.
    #[derive(Debug, Default, PartialEq)]
    struct Asked {
        first: bool,
        key: Option<String>,
        commit: Option<String>,
        clean: bool,
        anywhere: bool,
        results: Vec<String>,
        command: Vec<OsString>,
    }

    pub fn start(args: Vec<OsString>) -> Result<sys::Exit, String> {
        if let Some(exit) = sys::helper(&args) {
            return Ok(exit);
        }
        if let Some(ended) = boxed::enter(&args) {
            return ended;
        }
        #[cfg(feature = "cluster")]
        if let Some(ended) = crate::cluster::enter(&args) {
            return ended;
        }
        let ask = parse(args)?;
        if let Ask::Print(text) = ask {
            return Ok(print(&text));
        }
        if let Ask::Update { check } = ask {
            #[cfg(feature = "self-update")]
            return crate::update::update(check).map(|t| print(&t));
            #[cfg(not(feature = "self-update"))]
            {
                let _ = check;
                return Err("this buildq was built without the feature `self-update`".into());
            }
        }
        let machine = Machine::here();
        if let Ask::Run(Asked { first, key, commit, clean, anywhere, results, command }) = ask {
            let cfg = Config::load(&environment, &machine)?;
            for n in &cfg.notes {
                crate::say(n);
            }
            if commit.is_none() {
                let asked = guard::Asked { first, key: key.as_deref(), command: &command };
                if let Err(e) = guard::check(&cfg, &asked) {
                    crate::say(&e);
                    return Ok(sys::Exit::with(guard::REFUSED));
                }
            }
            // After the guard: code that is not trusted is never sent away.
            #[cfg(feature = "cluster")]
            let there = crate::cluster::plan(&cfg, anywhere, &results, &command, commit.is_some());
            // Without the cluster the build runs here, as it does when no machine helps.
            #[cfg(not(feature = "cluster"))]
            let _ = (anywhere, results);
            let boxed = commit.map(|c| Boxed::new(&cfg, &c, clean, key.as_deref())).transpose()?;
            let key = key.or_else(|| boxed.as_ref().map(|b| b.key().to_string()));
            return run::run(
                &cfg,
                &Job {
                    first,
                    key,
                    boxed,
                    command,
                    #[cfg(feature = "cluster")]
                    there,
                },
            );
        }
        if let Ask::Cluster(words) = &ask {
            #[cfg(feature = "cluster")]
            return crate::cluster::command(&Config::load(&environment, &machine)?, words);
            #[cfg(not(feature = "cluster"))]
            {
                let _ = words;
                return Err("this buildq was built without the feature `cluster`".into());
            }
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
        sys::Exit::with(i32::from(!ok))
    }

    fn parse(args: Vec<OsString>) -> Result<Ask, String> {
        let mut asked = Asked::default();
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
        if args.first().is_some_and(|a| a == "cluster") {
            let words: Option<Vec<String>> = args.iter().skip(1).map(|a| a.to_str().map(String::from)).collect();
            return words.map(Ask::Cluster).ok_or_else(|| "cluster: a word that is not UTF-8".into());
        }
        if args.first().is_some_and(|a| a == "self-update") {
            return match args.get(1) {
                None => Ok(Ask::Update { check: false }),
                Some(a) if a == "--check" && args.len() == 2 => Ok(Ask::Update { check: true }),
                Some(a) => Err(format!("self-update: unknown option {}", a.to_string_lossy())),
            };
        }
        let mut args = args.into_iter().peekable();
        while let Some(a) = args.next_if(|a| a.as_encoded_bytes().starts_with(b"-")) {
            match a.to_str() {
                Some("--") => break,
                Some("--first") => asked.first = true,
                Some("--key") => match args.next().and_then(|k| k.into_string().ok()) {
                    Some(k) if !k.is_empty() => asked.key = Some(k),
                    _ => return Err("--key needs a name".into()),
                },
                Some("--box") => match args.next().and_then(|c| c.into_string().ok()) {
                    Some(c) if !c.is_empty() => asked.commit = Some(c),
                    _ => return Err("--box needs a commit".into()),
                },
                Some("--clean") => asked.clean = true,
                Some("--anywhere") => asked.anywhere = true,
                Some("--result") => match args.next().and_then(|p| p.into_string().ok()) {
                    Some(p) if !p.is_empty() => asked.results.push(p),
                    _ => return Err("--result needs a path inside the tree".into()),
                },
                Some("--status") => return Ok(Ask::Status),
                Some("--help" | "-h") => return Ok(Ask::Print(HELP.into())),
                Some("--version" | "-V") => return Ok(Ask::Print(format!("buildq {}\n", env!("CARGO_PKG_VERSION")))),
                Some(o) if o.starts_with("--key=") && o.len() > 6 => {
                    asked.key = o.strip_prefix("--key=").map(String::from);
                }
                Some(o) if o.starts_with("--box=") && o.len() > 6 => {
                    asked.commit = o.strip_prefix("--box=").map(String::from);
                }
                Some(o) if o.starts_with("--result=") && o.len() > 9 => {
                    asked.results.extend(o.strip_prefix("--result=").map(String::from));
                }
                _ => return Err(format!("unknown option {}; try buildq --help", a.to_string_lossy())),
            }
        }
        asked.command = args.collect();
        if asked.command.is_empty() {
            return Err("no command; try buildq --help".into());
        }
        if asked.clean && asked.commit.is_none() {
            return Err("--clean works only with --box".into());
        }
        Ok(Ask::Run(asked))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn p(s: &str) -> Result<Ask, String> {
            parse(s.split_whitespace().map(OsString::from).collect())
        }

        fn job(first: bool, key: Option<&str>, command: &str) -> Result<Ask, String> {
            Ok(Ask::Run(Asked {
                first,
                key: key.map(String::from),
                command: command.split_whitespace().map(OsString::from).collect(),
                ..Asked::default()
            }))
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
            assert_eq!(p("self-update"), Ok(Ask::Update { check: false }));
            assert_eq!(p("self-update --check"), Ok(Ask::Update { check: true }));
            assert_eq!(p("-- top -b"), job(false, None, "top -b"));
        }

        #[test]
        fn a_box() {
            let of = |text| match p(text) {
                Ok(Ask::Run(Asked { commit, clean, .. })) => commit.map(|c| (c, clean)),
                _ => None,
            };
            assert_eq!(of("--box HEAD make"), Some(("HEAD".into(), false)));
            assert_eq!(of("--clean --box=a1 make"), Some(("a1".into(), true)));
        }

        #[test]
        fn another_machine() {
            let a = match p("--anywhere --result out/a --result=b.xml --key k make all") {
                Ok(Ask::Run(a)) => a,
                _ => Asked::default(),
            };
            assert!(a.anywhere && a.key.as_deref() == Some("k"));
            assert_eq!(a.results, ["out/a", "b.xml"]);
            assert_eq!(a.command, ["make", "all"]);
            assert_eq!(p("cluster"), Ok(Ask::Cluster(Vec::new())));
            assert_eq!(p("cluster join"), Ok(Ask::Cluster(vec!["join".into()])));
            assert_eq!(p("-- cluster up"), job(false, None, "cluster up"));
            assert!(p("--result make").is_err() && p("--result= make").is_err());
        }

        #[test]
        fn mistakes() {
            for bad in [
                "",
                "--first",
                "--key",
                "--key=",
                "--box",
                "--box=",
                "--box HEAD",
                "--clean make",
                "--frist make",
                "-x",
                "--",
                "top --twice",
                "self-update --chek",
                "set threads",
                "set a b c",
            ] {
                assert!(p(bad).is_err(), "{bad}");
            }
        }
    }
}
