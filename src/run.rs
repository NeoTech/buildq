//! One build, from the queue to its end.
//!
//! The process that waits in the queue, holds the locks and starts the command
//! is watched from outside (see `sys::guarded`): if one of the two is killed, no
//! compiler runs on without its locks.

use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::time::{Duration, Instant};

use crate::boxed::Boxed;
use crate::config::Config;
use crate::idle::{too_few, Idle, Meter};
use crate::pool::Pool;
use crate::settings::Live;
use crate::state::{above_limit, blocked_by_order, key_hash, Blocked, Phase, Shared, SLOTS};
use crate::sys::{self, Bounds, Exit, Freezer, Guard, Started, Wake};
use crate::{log, say};

/// Names the build that a process belongs to: `<record>:<sequence number>`.
const RUN_VAR: &str = "BUILDQ_RUN";

/// Exit code of buildq itself, the same as that of `env` and `timeout`.
pub const FAILED: i32 = 125;

/// Do not talk about waits that are shorter than this.
const QUIET_WAIT: Duration = Duration::from_millis(500);
const REMIND: Duration = Duration::from_secs(60);
/// On a loaded machine the owner of the internal lock may be slow. Only a long
/// time means that it is frozen.
const LOCK_IS_ODD: Duration = Duration::from_secs(5);
/// A build needs some seconds until its memory shows in the numbers.
const YOUNG_MS: u64 = 10_000;

pub fn is_young(age_ms: u64) -> bool {
    age_ms < YOUNG_MS
}

pub struct Job {
    pub first: bool,
    pub key: Option<String>,
    /// Run the command in a container.
    pub boxed: Option<Boxed>,
    pub command: Vec<OsString>,
    /// It may run on another machine of the cluster while this one is full.
    #[cfg(feature = "cluster")]
    pub there: Option<crate::cluster::Plan>,
}

/// What became of the wait in the queue.
enum Turn {
    Here,
    GaveUp(Exit),
    /// Another machine has a place for it.
    #[cfg(feature = "cluster")]
    There(Box<crate::cluster::Granted>),
}

/// How one stay in the queue ended.
enum Stay {
    Ended(Exit),
    #[cfg(feature = "cluster")]
    There(Box<crate::cluster::Granted>),
}

// ---- the start and the queue ---------------------------------------------------

pub fn run(cfg: &Config, job: &Job) -> Result<Exit, String> {
    if inside_a_run(cfg) {
        if job.boxed.is_some() {
            return Err("--box does not work inside another build".into());
        }
        // The outer build has its place and its threads. A second place could
        // wait for the first one for ever.
        return Ok(sys::become_command(&job.command).unwrap_or_else(|e| cannot_run(job, &e)));
    }
    let ended = sys::guarded(|guard| keep(cfg, job, guard));
    // Also here: somebody may have killed the other process.
    if let Some(b) = &job.boxed {
        b.remove();
    }
    ended
}

fn inside_a_run(cfg: &Config) -> bool {
    let Ok(v) = std::env::var(RUN_VAR) else {
        return false;
    };
    // The variable can outlive its build, in a server or a terminal that the
    // build started. Only a living build counts.
    let Some((slot, seq)) = v.split_once(':') else {
        return false;
    };
    Shared::look(&cfg.dir).is_some_and(|s| {
        s.others(None)
            .iter()
            .any(|(i, r)| r.phase == Phase::Running && i.to_string() == slot && r.seq.to_string() == seq)
    })
}

fn cannot_run(job: &Job, e: &io::Error) -> Exit {
    let program = job.command.first().map(OsStr::new).unwrap_or_default();
    say(&format!("cannot run {}: {e}", program.to_string_lossy()));
    sys::not_started(e)
}

// Without the cluster a build never comes back, so the loop runs once.
#[cfg_attr(not(feature = "cluster"), allow(clippy::never_loop, unused_assignments))]
fn keep(cfg: &Config, job: &Job, guard: &mut Guard) -> Result<Exit, String> {
    let mut live = Live::new(cfg.clone(), None);
    let shared = Shared::open(&cfg.dir)?;
    let arrived = Instant::now();
    let text = job.boxed.as_ref().map(Boxed::label).unwrap_or_default() + &show_command(&job.command);
    let mut told = Told::new();

    let key = job.key.as_deref().map_or(0, key_hash);
    let note = |waited: Duration, ran: Duration, exit: Exit, text: &str| {
        if let Some(path) = &cfg.log {
            if let Err(e) = log::append(path, waited, ran, exit, job.key.as_deref(), text) {
                say(&format!("cannot write the log {}: {e}", path.display()));
            }
        }
    };
    #[cfg(feature = "cluster")]
    let mut away = crate::cluster::Away::new(job.there.clone());
    // A build that comes back from another machine has its old place in the order.
    let mut again: Option<crate::state::Record> = None;
    loop {
        // Get a place in the table.
        let (slot, record) = loop {
            let why = match shared.lock().map_err(|e| format!("lock: {e}"))? {
                Some(g) => match shared.join(&g, job.first, key, again.as_ref()).map_err(|e| format!("state: {e}"))? {
                    Some(place) => break place,
                    None => (0, format!("all {SLOTS} places are taken")),
                },
                None => (NO_LOCK, FROZEN.to_string()),
            };
            told.waiting(why);
            guard.wait([Wake::NEVER; 2], 200);
            if let Some(exit) = guard.given_up() {
                return Ok(exit);
            }
        };
        again = Some(record);
        let result: Result<Stay, String> = (|| {
            let _ = sys::create_private(&shared.command_path(slot)).and_then(|mut f| {
                let key = job.key.as_deref().unwrap_or("").replace(char::is_control, " ");
                f.write_all(format!("{text}\n{key}\n").as_bytes())
            });
            let mut pool = Pool::new(&shared, slot, record, cfg)
                .map_err(|e| format!("cannot make the job server in {}: {e}", cfg.dir.display()))?;
            let turn = wait_for_turn(
                &mut live,
                job,
                &shared,
                slot,
                &mut pool,
                guard,
                &mut told,
                #[cfg(feature = "cluster")]
                &mut away,
            )?;
            match turn {
                Turn::Here => {}
                Turn::GaveUp(exit) => return Ok(Stay::Ended(exit)),
                #[cfg(feature = "cluster")]
                Turn::There(granted) => return Ok(Stay::There(granted)),
            }
            let waited = arrived.elapsed();
            told.started(waited);
            let started = Instant::now();
            let exit = run_command(&mut live, job, &mut pool, slot, guard);
            if let Some(b) = &job.boxed {
                b.remove();
            }
            let exit = exit?;
            note(waited, started.elapsed(), exit, &text);
            Ok(Stay::Ended(exit))
        })();
        // Also before a run on another machine: there it has no place and no thread here.
        shared.leave(slot);
        match result? {
            Stay::Ended(exit) => return Ok(exit),
            #[cfg(feature = "cluster")]
            Stay::There(granted) => {
                let (waited, started) = (arrived.elapsed(), Instant::now());
                let on = format!("on {}: {text}", granted.name());
                if let Some(exit) = away.run(cfg, *granted, guard) {
                    note(waited, started.elapsed(), exit, &on);
                    return Ok(exit);
                }
            }
        }
    }
}

/// May a build that waits for this reason go to another machine? Not when it waits
/// for its key or for the owner: these are wishes that count everywhere.
#[cfg(feature = "cluster")]
fn another_machine_helps(kind: u8) -> bool {
    matches!(kind, 3 | 4 | 5 | 6 | 8 | 9 | 10 | 12)
}

const PAUSED: &str = "buildq is paused, no new build starts (go on: `buildq set paused off`, or p in `buildq top`)";
const NO_LOCK: u8 = 1;
const BRAKED: &str = "the disk or the memory cannot follow: a new build waits until the brake is off";
/// A wait that is always short, so nobody needs to know.
const COUNTING: u8 = 11;
const FROZEN: &str = "another buildq process holds the internal lock; is one frozen? (see buildq --status)";

#[allow(clippy::too_many_arguments)]
fn wait_for_turn(
    live: &mut Live,
    job: &Job,
    shared: &Shared,
    slot: usize,
    pool: &mut Pool,
    guard: &mut Guard,
    told: &mut Told,
    #[cfg(feature = "cluster")] away: &mut crate::cluster::Away,
) -> Result<Turn, String> {
    let name = |s: usize| {
        let pid = shared.others(None).iter().find(|(i, _)| *i == s).map_or(0, |(_, r)| r.pid);
        let (command, _) = shared.command_and_key(s);
        let short: String = command.chars().take(60).collect();
        let dots = if short.len() < command.len() { "..." } else { "" };
        format!("{short}{dots} (pid {pid})")
    };
    let mut processors = Meter::default();
    pool.configure(&live.cfg, false);
    loop {
        if live.look() {
            pool.configure(&live.cfg, live.error.is_some());
        }
        let cfg = &live.cfg;
        pool.drain_events();
        pool.look_at_heat();
        let idle = processors.look(cfg);
        let mut only_thread = false;
        let why = match shared.lock().map_err(|e| format!("lock: {e}"))? {
            None => (NO_LOCK, FROZEN.to_string()),
            Some(_guard) => {
                let others = shared.others(Some(slot));
                let running: Vec<_> = others.iter().filter(|(_, r)| r.phase == Phase::Running).collect();
                let now = sys::now_ms();
                let young = running.iter().filter(|(_, r)| is_young(now.saturating_sub(r.since))).count();
                let need = cfg.min_free.saturating_mul(1 + young as u64);
                if cfg.first_after.is_some_and(|m| now.saturating_sub(pool.record().since) as f64 >= m * 60_000.0) {
                    pool.set_first();
                }
                let order = blocked_by_order(pool.record(), &others, &sys::is_stopped);
                // One build always runs, or nothing would ever go on.
                let hot = pool.too_hot().filter(|_| !running.is_empty());
                // The builds that run measure it. A new one would only wait with them.
                let braked = running.iter().any(|(_, r)| r.braked);
                let busy = overload(load(cfg), cfg.max_load).filter(|_| !running.is_empty());
                let few = too_few(idle, cfg.min_free_processors, young).filter(|_| !running.is_empty());
                match order {
                    _ if cfg.paused => (7, PAUSED.into()),
                    Some(Blocked::Key(s)) => {
                        (2, format!("key `{}` is in use by {}", job.key.as_deref().unwrap_or(""), name(s)))
                    }
                    Some(Blocked::Behind(s, n)) => (3, format!("{n} ahead in the queue, next is {}", name(s))),
                    None if running.len() >= cfg.max_runs => {
                        (4, format!("running builds: {}, limit {}", running.len(), cfg.max_runs))
                    }
                    None if hot.is_some() => {
                        let (why, until) = hot.unwrap_or_default();
                        (8, format!("{why}: a new build waits until it is {until}"))
                    }
                    None if braked => (12, BRAKED.into()),
                    None if busy.is_some() => {
                        let (now, limit) = busy.unwrap_or_default();
                        (9, format!("load {now:.1}: a new build waits until it is not above {limit}"))
                    }
                    // A second build waits this one moment, or many could start at once.
                    None if idle == Idle::NotYet && cfg.min_free_processors.is_some() && !running.is_empty() => {
                        (COUNTING, String::new())
                    }
                    None if few.is_some() => {
                        let (free, needed) = few.unwrap_or_default();
                        (10, format!("{free:.1} processors are free: a new build waits until there are {needed}"))
                    }
                    None => match available_memory(cfg) {
                        Some(free) if free < need => {
                            (5, format!("{} of memory available, {} needed", gib(free), gib(need)))
                        }
                        // Unreadable numbers do not stop the work.
                        _ => {
                            if pool.start().map_err(|e| format!("state: {e}"))? {
                                // Under the mutex: two that start together must see each other.
                                if let Some(n) = cfg.processors_per_run {
                                    let pids: Vec<_> = running.iter().map(|(_, r)| r.pid).collect();
                                    if let Err(e) = sys::use_processors(n, &pids) {
                                        say(&format!("this build sees all processors: {e}"));
                                    }
                                }
                                #[cfg(feature = "cluster")]
                                away.stop();
                                return Ok(Turn::Here);
                            }
                            only_thread = true;
                            (6, format!("all {} threads are in use", cfg.threads))
                        }
                    },
                }
            }
        };
        pool.set_hungry(only_thread);
        let tick = pool.tick().min(500);
        // The first of the two counts: the turn here, above, or a yes from there.
        #[cfg(feature = "cluster")]
        let tick = match away.look(&live.cfg, another_machine_helps(why.0)) {
            Some(granted) => return Ok(Turn::There(granted)),
            None => away.tick(tick),
        };
        told.waiting(why);
        guard.wait(pool.wakes(), tick);
        if let Some(exit) = guard.given_up() {
            return Ok(Turn::GaveUp(exit));
        }
    }
}

fn run_command(live: &mut Live, job: &Job, pool: &mut Pool, slot: usize, guard: &mut Guard) -> Result<Exit, String> {
    // The limits of the scope and the start itself use the values of this moment.
    let cfg = &live.cfg;
    let auth = format!("-j{} --jobserver-auth={}", cfg.threads, pool.auth());
    let mut env = vec![(RUN_VAR, format!("{slot}:{}", pool.record().seq)), ("CARGO_MAKEFLAGS", auth.clone())];
    if cfg.makeflags {
        env.push(("MAKEFLAGS", format!(" {auth}")));
    }
    let bounds = cfg.scope.then_some(Bounds {
        cpu_weight: cfg.cpu_weight,
        memory_high: cfg.memory_high,
        memory_max: cfg.memory_max,
        swap_max: cfg.swap_max,
    });
    pool.balance();
    let inside = job.boxed.as_ref().map(|b| b.command(&job.command));
    let command = inside.as_ref().unwrap_or(&job.command);
    if let Started::Failed(e) = guard.start(bounds, command, &env)? {
        return Ok(cannot_run(job, &e));
    }

    let mut pause = guard.freezer().map(|f| Pause::new(f, job.boxed.as_ref()));
    let mut wait = 0;
    let (mut told_brake, mut told_heat) = (false, false);
    loop {
        guard.wait(pool.wakes(), wait);
        if let Some(exit) = guard.attend() {
            return Ok(exit);
        }
        pool.drain_events();
        if live.look() {
            pool.configure(&live.cfg, live.error.is_some());
        }
        if let Some(p) = &mut pause {
            let above = above_limit(pool.record(), &pool.others(), live.cfg.max_runs);
            if p.look(above && !guard.told_to_stop(), pool, live.cfg.max_runs) {
                wait = pool.tick().min(500);
                continue;
            }
        }
        wait = pool.balance();
        if pool.record().braked && !told_brake {
            told_brake = true;
            say("the disk or the memory is overloaded; no new threads for this build until that ends");
        }
        if let Some((why, until)) = pool.too_hot().filter(|_| !told_heat) {
            told_heat = true;
            say(&format!("{why}: no new threads for this build until it is {until}"));
        }
    }
}

/// A build above `max_runs` stands still until it is its turn again.
struct Pause<'a> {
    freezer: Freezer,
    /// Its container is not in the scope.
    boxed: Option<&'a Boxed>,
    since: Option<Instant>,
    /// Somebody waits for a file that this build has locked, so it must go on.
    needed: bool,
}

impl Pause<'_> {
    fn new(freezer: Freezer, boxed: Option<&Boxed>) -> Pause<'_> {
        Pause { freezer, boxed, since: None, needed: false }
    }

    /// True while the build stands still.
    fn look(&mut self, above: bool, pool: &mut Pool, limit: usize) -> bool {
        if self.since.is_some() && above && self.freezer.holds_up_others() {
            say("another program waits for a lock of this build, so it goes on above the limit");
            self.needed = true;
        }
        let freeze = above && !self.needed;
        match (freeze, self.since) {
            (true, None) => {
                if self.freezer.freeze(true).is_err() {
                    // Not possible here: it runs on, as before.
                    self.needed = true;
                    return false;
                }
                self.since = Some(Instant::now());
                say(&format!("more builds run than max_runs ({limit}): this one stands still until its turn"));
            }
            (false, Some(since)) => {
                if self.freezer.freeze(false).is_err() || !self.boxed.is_none_or(Boxed::goes_on) {
                    return true;
                }
                self.since = None;
                pool.thaw();
                say(&format!("the build goes on after {:.0} s", since.elapsed().as_secs_f64()));
            }
            _ => {}
        }
        // It takes a moment until all processes stand. Before that they may still
        // use their threads.
        if self.since.is_some()
            && !pool.record().frozen
            && self.freezer.is_frozen()
            && self.boxed.is_none_or(Boxed::stands_still)
        {
            pool.freeze();
        }
        self.since.is_some()
    }
}

impl Drop for Pause<'_> {
    /// What stays after the build, such as a server, must not stand still.
    fn drop(&mut self) {
        if self.since.is_some() {
            let _ = self.freezer.freeze(false);
        }
    }
}

// ---- small things ------------------------------------------------------------

/// Tells the user what we wait for: when the reason changes, and each minute.
struct Told {
    begin: Instant,
    last: Option<(u8, Instant)>,
    no_lock: Option<Instant>,
}

impl Told {
    fn new() -> Told {
        Told { begin: Instant::now(), last: None, no_lock: None }
    }

    fn waiting(&mut self, (kind, text): (u8, String)) {
        if kind == COUNTING {
            return;
        }
        if kind != NO_LOCK {
            self.no_lock = None;
        } else if self.no_lock.get_or_insert_with(Instant::now).elapsed() < LOCK_IS_ODD {
            return;
        }
        let news = match self.last {
            None => self.begin.elapsed() >= QUIET_WAIT,
            Some((k, at)) => (k != kind && at.elapsed() >= QUIET_WAIT) || at.elapsed() >= REMIND,
        };
        if news {
            self.last = Some((kind, Instant::now()));
            say(&format!("waiting: {text}"));
        }
    }

    fn started(&self, waited: Duration) {
        if self.last.is_some() {
            say(&format!("started after {:.1} s", waited.as_secs_f64()));
        }
    }
}

pub fn available_memory(cfg: &Config) -> Option<u64> {
    match &cfg.meminfo {
        None => sys::available_memory(),
        Some(file) => sys::memory_line(&std::fs::read_to_string(file).ok()?, "MemAvailable:"),
    }
}

pub fn load(cfg: &Config) -> Option<[f64; 3]> {
    match &cfg.loadavg {
        None => sys::load(),
        Some(file) => sys::load_line(&std::fs::read_to_string(file).ok()?),
    }
}

/// The load of the last minute and its limit, if it is above the limit.
pub fn overload(load: Option<[f64; 3]>, limit: Option<f64>) -> Option<(f64, f64)> {
    let ([now, ..], limit) = (load?, limit?);
    (now > limit).then_some((now, limit))
}

pub fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64)
}

/// The command on one line, for people.
fn show_command(command: &[OsString]) -> String {
    let words: Vec<String> = command
        .iter()
        .map(|w| {
            let w: String = w.to_string_lossy().chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
            if w.is_empty() || w.contains(' ') {
                format!("'{w}'")
            } else {
                w
            }
        })
        .collect();
    words.join(" ")
}
