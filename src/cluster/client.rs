//! A build that goes to another machine.
//!
//! The build waits in the local queue as always. Meanwhile a thread asks the
//! members of the cluster for a place (`Scout`). The process of the build takes
//! what comes first, its turn here or a yes from there, so it never runs twice.
//! `run_there` then sends the files and the command, and shows what comes back.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Write;
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::sync::{self, Entry, Index, Receive, Roots};
use super::wire::{self, Channel, Fault, Get, Put};
use super::{own_name, secret, system, Ask, Found as List, Project, Run, STAY, TRAVELS};
use crate::boxed::folder_name;
use crate::config::Config;
use crate::run::FAILED;
use crate::say;
use crate::snapshot::clean;
use crate::sys::{Exit, Guard};

/// A machine that said no is asked again after this.
const ASK_AGAIN: Duration = Duration::from_secs(3);
/// After the caller asked the build to end, the helper gets this long to say how
/// it ended.
const END: Duration = Duration::from_secs(10);

/// What a build needs to go to another machine. Made before it waits.
#[derive(Clone, Debug)]
pub struct Plan {
    secret: [u8; 32],
    /// The tree that is sent.
    root: PathBuf,
    /// The folder of the caller inside it.
    folder: String,
    command: Vec<String>,
    env: Vec<String>,
    tools: Vec<String>,
    results: Vec<String>,
    project: Project,
}

/// Does this build go to another machine when this one is full? `asked`: the caller
/// wrote `--anywhere`. None means that it stays here, as every build did before.
pub fn plan(cfg: &Config, asked: bool, results: &[String], command: &[OsString], boxed: bool) -> Option<Plan> {
    // The first look is at one file. Without it, nothing else happens.
    if !super::is_on(cfg) || std::env::var(STAY).is_ok_and(|v| v == "off") {
        return None;
    }
    let stays = |why: &str| {
        if asked {
            say(&format!("this build stays here: {why}"));
        }
        None
    };
    let secret = match secret(cfg) {
        Ok(Some(secret)) => secret,
        Ok(None) => return None,
        Err(e) => return stays(&e),
    };
    if boxed {
        return stays("a build in a box is never sent to another machine");
    }
    let Ok(here) = std::env::current_dir() else { return stays("the current folder is not known") };
    let root = sync::root_of(&here);
    let project = match std::fs::read_to_string(root.join(".buildq")) {
        Ok(text) => match Project::parse(&text) {
            Ok(project) => project,
            Err(e) => return stays(&format!("{}: {e}", root.join(".buildq").display())),
        },
        Err(_) => Project::default(),
    };
    let Some(command) = command.iter().map(|w| w.to_str().map(String::from)).collect::<Option<Vec<String>>>() else {
        return stays("its command is not UTF-8");
    };
    if !asked && !project.allows(&command) {
        return None;
    }
    let inside = here.strip_prefix(&root).ok().and_then(|rest| {
        let parts: Option<Vec<&str>> = rest.components().map(|c| c.as_os_str().to_str()).collect();
        parts.map(|p| p.join("/"))
    });
    let Some(folder) = inside.filter(|f| f.is_empty() || sync::valid(f)) else {
        return stays("the name of its folder cannot go to another machine");
    };
    // The program itself, if the PATH finds it, and what the project names.
    let mut tools = project.needs.clone();
    let program = command.first().cloned().unwrap_or_default();
    if !program.contains(std::path::is_separator) {
        if program == "cargo" {
            tools.push("rustc".into());
        }
        tools.push(program);
    }
    tools.sort();
    tools.dedup();
    let names = TRAVELS.iter().map(|n| n.to_string()).chain(project.env.iter().chain(&cfg.cluster.env).cloned());
    let env = names.filter_map(|n| std::env::var(&n).ok().map(|v| [n, v])).flatten().collect();
    let mut results: Vec<String> = results.iter().chain(&project.results).cloned().collect();
    results.dedup();
    if let Some(bad) = results.iter().find(|r| !sync::valid(r.trim_end_matches('/'))) {
        return stays(&format!("the result `{}` is not a path inside the tree", clean(bad)));
    }
    Some(Plan { secret, root, folder, command, env, tools, results, project })
}

impl Plan {
    fn here(&self) -> PathBuf {
        if self.folder.is_empty() {
            self.root.clone()
        } else {
            self.root.join(&self.folder)
        }
    }

    /// Where results go. The output of cargo can be somewhere else than `target`.
    fn roots(&self) -> Roots {
        let target = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from).filter(|t| !t.as_os_str().is_empty());
        let target = target.map(|t| if t.is_absolute() { t } else { self.here().join(t) });
        Roots { tree: self.root.clone(), target: Some(target.unwrap_or_else(|| self.root.join("target"))) }
    }
}

/// A helper that said yes, and what it needs next.
pub struct Granted {
    ch: Channel,
    name: String,
    address: SocketAddr,
    entries: Vec<Entry>,
    tools: Vec<String>,
}

impl Granted {
    pub fn name(&self) -> &str {
        &self.name
    }
}

enum News {
    Yes(Box<Granted>),
    /// Why no machine takes it, for the user.
    Note(String),
    /// It can never go: the reason.
    Never(String),
}

/// Asks the other machines while the build waits here.
pub struct Scout {
    news: Receiver<News>,
    stop: Arc<AtomicBool>,
}

impl Drop for Scout {
    /// The thread ends by itself, and a yes that nobody took ends with its connection.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The machines that a build can ask: what the serve program found, and the list
/// of the settings. The freest ones first.
fn candidates(cfg: &Config, plan: &Plan) -> Vec<(SocketAddr, String)> {
    let mut all: Vec<(SocketAddr, String, u64)> = Vec::new();
    let systems = plan.systems();
    for peer in List::read(cfg).map(|l| l.peers).unwrap_or_default() {
        let fits = peer.fault.is_empty() && systems.contains(&peer.info.system);
        if let (true, Ok(address)) = (fits, peer.address.parse()) {
            all.push((address, peer.info.name, peer.info.threads.saturating_sub(peer.info.busy)));
        }
    }
    for peer in &cfg.cluster.peers {
        let with_port = if peer.contains(':') { peer.clone() } else { format!("{peer}:{}", cfg.cluster.port) };
        let address = with_port.to_socket_addrs().ok().and_then(|mut a| a.find(SocketAddr::is_ipv4));
        if let Some(address) = address.filter(|a| !all.iter().any(|(known, ..)| known == a)) {
            all.push((address, peer.clone(), 0));
        }
    }
    all.sort_by_key(|(_, _, free)| std::cmp::Reverse(*free));
    all.into_iter().map(|(address, name, _)| (address, name)).collect()
}

impl Plan {
    fn systems(&self) -> Vec<String> {
        if self.project.systems.is_empty() {
            vec![system()]
        } else {
            self.project.systems.clone()
        }
    }

    fn index_file(&self, cfg: &Config) -> PathBuf {
        cfg.cluster.dir.join("sent").join(folder_name(&self.root.to_string_lossy()))
    }

    /// The files of the tree as they are now.
    fn files(&self, cfg: &Config) -> Result<Vec<Entry>, String> {
        let file = self.index_file(cfg);
        let mut index = Index::load(&file);
        let entries = sync::scan(&Roots::plain(&self.root), &sync::list(&self.root)?, &mut index)?;
        // Only saves time the next time.
        let _ = file.parent().map(std::fs::create_dir_all);
        let _ = index.save(&file);
        Ok(entries)
    }
}

impl Scout {
    /// `not`: machines that this build has tried already.
    pub fn start(cfg: &Config, plan: &Plan, not: &[SocketAddr]) -> Option<Scout> {
        let (tell, news) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let (cfg, plan, not, stopped) = (cfg.clone(), plan.clone(), not.to_vec(), stop.clone());
        let work = move || {
            let name = own_name(&cfg);
            let here = plan.here();
            // Names and versions in turn, as the helper compares them.
            let tools: Vec<String> =
                plan.tools.iter().flat_map(|t| [t.clone(), super::version_of(t, &here, &plan.env)]).collect();
            let ask = Ask {
                from: name.clone(),
                root: plan.root.to_string_lossy().into_owned(),
                systems: plan.systems(),
                labels: plan.project.labels.clone(),
                memory: plan.project.memory,
                tools: plan.tools.clone(),
            };
            let mut refused: HashMap<SocketAddr, (Instant, String)> = HashMap::new();
            let mut told = String::new();
            let begin = Instant::now();
            while !stopped.load(Ordering::Relaxed) {
                for (address, known_as) in candidates(&cfg, &plan) {
                    if stopped.load(Ordering::Relaxed) {
                        return;
                    }
                    if not.contains(&address) || refused.get(&address).is_some_and(|(at, _)| at.elapsed() < ASK_AGAIN) {
                        continue;
                    }
                    let answer =
                        Channel::connect(address, &plan.secret, Duration::from_millis(1500)).and_then(|mut ch| {
                            let gone = |e: std::io::Error| Fault::Gone(e.to_string());
                            ch.send(wire::HELLO, &Put::default().text(env!("CARGO_PKG_VERSION")).text(&name).0)
                                .map_err(gone)?;
                            ch.send(wire::ASK, &ask.put()).map_err(gone)?;
                            Ok((ch.expect(wire::YES), ch))
                        });
                    let no = match answer {
                        Ok((Ok(_), ch)) => {
                            let news = match plan.files(&cfg) {
                                Ok(entries) => {
                                    let name = clean(&known_as);
                                    News::Yes(Box::new(Granted { ch, name, address, entries, tools: tools.clone() }))
                                }
                                Err(e) => News::Never(e),
                            };
                            let _ = tell.send(news);
                            return;
                        }
                        Ok((Err(no), _)) => no,
                        Err(fault) => fault.text(),
                    };
                    refused.insert(address, (Instant::now(), format!("{}: {}", clean(&known_as), clean(&no))));
                }
                // After a moment, and when it changes: why the build is still here.
                let mut reasons: Vec<&str> = refused.values().map(|(_, why)| why.as_str()).collect();
                reasons.sort();
                let now = reasons.join("; ");
                if begin.elapsed() > Duration::from_secs(2) && now != told && !now.is_empty() {
                    told = now.clone();
                    let _ = tell.send(News::Note(now));
                }
                for _ in 0..10 {
                    if !stopped.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        };
        std::thread::Builder::new().name("scout".into()).spawn(work).ok()?;
        Some(Scout { news, stop })
    }

    /// A helper that said yes, if there is one now. Err: no machine will ever take
    /// this build, so nobody needs to ask on.
    pub fn found(&self) -> Result<Option<Box<Granted>>, ()> {
        loop {
            match self.news.try_recv() {
                Ok(News::Yes(granted)) => return Ok(Some(granted)),
                Ok(News::Note(why)) => say(&format!("no other machine takes it now ({why})")),
                Ok(News::Never(why)) => {
                    say(&format!("this build stays here: {why}"));
                    return Err(());
                }
                Err(TryRecvError::Empty) => return Ok(None),
                Err(TryRecvError::Disconnected) => return Err(()),
            }
        }
    }
}

/// How a build on another machine ended.
enum There {
    Done(Exit),
    /// It did not come to an end there, and goes back into the queue here. The
    /// machine is not asked again for this build.
    Back(SocketAddr),
}

/// Run the build on the helper that said yes.
fn run_there(cfg: &Config, plan: &Plan, mut granted: Granted, guard: &mut Guard) -> There {
    let begin = Instant::now();
    let mut started = false;
    let name = granted.name.clone();
    let index = plan.index_file(cfg).with_extension(format!("results-{}", std::process::id()));
    let _note = super::AwayNote::new(cfg, &format!("on {name}: {}", plan.command.join(" ")));
    let ended = there(plan, &mut granted, guard, &mut started, &index);
    let _ = std::fs::remove_file(&index);
    match ended {
        Ok(exit) => There::Done(exit),
        Err(why) => {
            let why = clean(&why);
            if started {
                // The first run was in a copy on the other machine and brought nothing
                // back, so a second run here begins as if it had never been.
                let after = begin.elapsed().as_secs_f64();
                say(&format!("{name} is lost after {after:.0} s ({why}): the build starts again here"));
            } else {
                say(&format!("{name} does not take it ({why}): the build waits here again"));
            }
            There::Back(granted.address)
        }
    }
}

fn there(
    plan: &Plan,
    granted: &mut Granted,
    guard: &mut Guard,
    started: &mut bool,
    index: &Path,
) -> Result<Exit, String> {
    let Granted { ch, name, entries, tools, .. } = granted;
    let begin = Instant::now();
    let stats = sync::send(ch, &Roots::plain(&plan.root), entries)?;
    say(&format!(
        "runs on {name}: sent {} of {} files, {:.1} MB, in {:.1} s",
        stats.sent,
        stats.files,
        stats.bytes as f64 / 1e6,
        begin.elapsed().as_secs_f64()
    ));
    let run = Run {
        folder: plan.folder.clone(),
        command: plan.command.clone(),
        env: plan.env.clone(),
        tools: tools.clone(),
        results: plan.results.clone(),
    };
    ch.send(wire::RUN, &run.put()).map_err(|e| e.to_string())?;
    ch.expect(wire::STARTED)?;
    *started = true;

    let (mut out, mut err) = (std::io::stdout(), std::io::stderr());
    let mut beat = Instant::now();
    // The caller asked the build to end: how, and when.
    let mut asked: Option<(Exit, Instant)> = None;
    let code = loop {
        match &asked {
            None => {
                if let Some(exit) = guard.given_up() {
                    // Only numbers that mean the same on each system.
                    let number = exit.signal().filter(|n| [1, 2, 3, 9, 15].contains(n)).unwrap_or(15);
                    let _ = ch.send(wire::SIGNAL, &Put::default().number(u64::from(number.unsigned_abs())).0);
                    asked = Some((exit, Instant::now()));
                }
            }
            // It does not answer: its builds end when this connection ends.
            Some((exit, since)) if since.elapsed() > END => return Ok(*exit),
            Some(_) => {}
        }
        let message = ch.poll(Duration::from_millis(100));
        match (message, &asked) {
            (Ok(Some((wire::OUT, body))), _) => {
                let (stream, bytes) = body.split_first().ok_or("an empty piece of output")?;
                // A closed output of ours is no reason to stop the build, as for a local one.
                let _ =
                    if *stream == 2 { err.write_all(bytes) } else { out.write_all(bytes).and_then(|()| out.flush()) };
            }
            (Ok(Some((wire::EXIT, body))), _) => break Get::new(&body).number()? as u32 as i32,
            (Ok(Some((wire::BEAT_KIND, _))) | Ok(None), _) => {}
            (Ok(Some((wire::NO, body))), _) => return Err(Get::new(&body).text()?),
            (Ok(Some((kind, _))), _) => return Err(format!("a message of kind {kind} while the build runs")),
            // Lost while it ended anyway: the caller wanted no result.
            (Err(_), Some((exit, _))) => return Ok(*exit),
            (Err(e), None) => return Err(format!("the connection ended: {e}")),
        }
        if ch.heard.elapsed() > wire::SILENCE {
            return match asked {
                Some((exit, _)) => Ok(exit),
                None => Err("no sign of life".into()),
            };
        }
        if beat.elapsed() >= wire::BEAT {
            beat = Instant::now();
            let _ = ch.send(wire::BEAT_KIND, &[]);
        }
    };
    let mut exit = asked.map_or(Exit::with(code), |(exit, _)| exit);
    if !plan.results.is_empty() {
        let roots = plan.roots();
        let got = Receive { roots: &roots, index, only: Some(&plan.results), remove: false, part: None }.run(ch);
        match got {
            Ok(stats) => say(&format!("{} result files came back, {:.1} MB", stats.sent, stats.bytes as f64 / 1e6)),
            Err(e) => {
                let _ = ch.send(wire::NO, &Put::default().text(&e).0);
                say(&format!("the results did not come back from {name}: {}", clean(&e)));
                // The build has ended, so it does not run again. But a caller that
                // needs the files must not take this for a success.
                if exit == Exit::with(0) {
                    exit = Exit::with(FAILED);
                }
            }
        }
    }
    let _ = ch.poll(Duration::from_secs(2));
    Ok(exit)
}

/// The part of a waiting build that looks at the other machines.
pub struct Away {
    /// None: this build stays here.
    plan: Option<Plan>,
    /// Machines that did not bring it to an end.
    tried: Vec<SocketAddr>,
    scout: Option<Scout>,
}

impl Away {
    pub fn new(plan: Option<Plan>) -> Away {
        Away { plan, tried: Vec::new(), scout: None }
    }

    /// Called each time the build must wait here. `helps`: it waits for something
    /// that another machine does not have. A helper that said yes, if there is one.
    pub fn look(&mut self, cfg: &Config, helps: bool) -> Option<Box<Granted>> {
        let plan = self.plan.as_ref()?;
        if !helps {
            // For example its key is in use: then it must not run anywhere.
            self.scout = None;
            return None;
        }
        if self.scout.is_none() {
            self.scout = Scout::start(cfg, plan, &self.tried);
        }
        match self.scout.as_ref()?.found() {
            Ok(None) => None,
            Ok(Some(granted)) => {
                self.scout = None;
                Some(granted)
            }
            Err(()) => {
                self.stop();
                self.plan = None;
                None
            }
        }
    }

    /// While a scout asks, the build looks often for its answer.
    pub fn tick(&self, ms: u64) -> u64 {
        if self.scout.is_some() {
            ms.min(100)
        } else {
            ms
        }
    }

    /// The build starts here: a yes that comes now is not taken.
    pub fn stop(&mut self) {
        self.scout = None;
    }

    /// Run the build there. None: it must wait here again.
    pub fn run(&mut self, cfg: &Config, granted: Granted, guard: &mut Guard) -> Option<Exit> {
        let plan = self.plan.as_ref()?;
        match run_there(cfg, plan, granted, guard) {
            There::Done(exit) => Some(exit),
            There::Back(address) => {
                self.tried.push(address);
                None
            }
        }
    }
}
