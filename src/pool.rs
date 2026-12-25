//! The share of one build in the common pool of threads.
//!
//! Each build has its own fifo, which speaks the job server protocol of GNU
//! make: read a byte to start a step, write it back at the end. A byte goes in
//! only after a thread of the common pool was locked for it. So the bytes can
//! get lost with the build, but the threads cannot.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::Arc;

use crate::brake::{self, Brake};
use crate::config::Config;
use crate::state::{Phase, Record, Shared};
use crate::sys;

/// A thread that a build does not use for this long goes to a build that can.
const SPARE_MS: u64 = 100;
/// After that the build asks again after this time, then after twice the time ...
const ASK_AGAIN_MS: u64 = 250;
const ASK_AGAIN_MAX_MS: u64 = 2000;

/// Look at the pool at least this often, even if nothing woke us.
const TICK_MS: u64 = 1000;
const TICK_WITHOUT_INOTIFY_MS: u64 = 10;

/// How many threads a build may keep while others want more: an equal part of
/// what the builds that want nothing leave over.
pub fn fair_share(threads: usize, others: &[(usize, Record)]) -> usize {
    let content: usize = others.iter().filter(|(_, r)| !r.hungry).map(|(_, r)| usize::from(r.held)).sum();
    let hungry = 1 + others.iter().filter(|(_, r)| r.hungry).count();
    (threads.saturating_sub(content) / hungry).max(1)
}

#[derive(Debug, PartialEq)]
pub enum Step {
    /// Offer the build one more thread.
    Grow,
    /// Give this many unread bytes back to the pool.
    Shrink(usize),
    /// Too much here, and nothing unread: catch the next bytes that come back.
    Catch(usize),
    /// The build does not use its offer, others need it.
    Yield,
    Rest,
}

pub struct View {
    pub held: usize,
    /// Of these, how many do not fit into the pool since it became smaller.
    pub surplus: usize,
    pub unread: usize,
    pub share: usize,
    /// The most that this build may hold now (see brake.rs).
    pub allowed: usize,
    /// The last growth was too short a time ago.
    pub paced: bool,
    /// Another build has less than its share (or no place in the pool) and wants more.
    pub needy: bool,
    /// Another build wants more.
    pub wanted: bool,
    /// The offer has been left unread for SPARE_MS.
    pub idle: bool,
    /// We gave up our offer a short time ago.
    pub resting: bool,
}

pub fn decide(v: &View) -> Step {
    let most = if v.needy { v.allowed.min(v.share) } else { v.allowed };
    // One thread stays with the build in any case.
    let over = v.held.saturating_sub(most).max(v.surplus.min(v.held.saturating_sub(1)));
    if over > 0 {
        return match v.unread.min(over) {
            0 => Step::Catch(over),
            n => Step::Shrink(n),
        };
    }
    match v.unread {
        0 if v.held == most || v.paced => Step::Rest,
        0 if v.resting && v.wanted => Step::Rest,
        0 => Step::Grow,
        1 if v.idle && v.wanted => Step::Yield,
        1 => Step::Rest,
        n => Step::Shrink(n - 1),
    }
}

pub struct Pool<'a> {
    shared: &'a Shared,
    slot: usize,
    cfg: Config,
    brake: Brake,
    record: Record,
    /// Locked threads. The first one is for the step that every build may run
    /// without reading a byte.
    tokens: Vec<usize>,
    fifo: File,
    pub fifo_path: PathBuf,
    inotify: Option<(sys::Inotify, i32)>,
    catcher: Option<Catcher>,
    spare_since: u64,
    offered: bool,
    rest_until: u64,
    rest_ms: u64,
}

impl<'a> Pool<'a> {
    pub fn new(shared: &'a Shared, slot: usize, record: Record, cfg: &Config) -> io::Result<Self> {
        let fifo_path = shared.fifo_path(slot);
        let _ = std::fs::remove_file(&fifo_path);
        sys::mkfifo(&fifo_path)?;
        let fifo = OpenOptions::new().read(true).write(true).custom_flags(libc::O_NONBLOCK).open(&fifo_path)?;
        // Without inotify (its user limits can be used up) we look often instead.
        let inotify = sys::Inotify::new()
            .and_then(|i| {
                i.watch(&shared.state_path(), false)?;
                let w = i.watch(&fifo_path, true)?;
                Ok((i, w))
            })
            .ok();
        Ok(Pool {
            shared,
            slot,
            cfg: cfg.clone(),
            brake: Brake::new(cfg.pressure, false, 0),
            record,
            tokens: Vec::new(),
            fifo,
            fifo_path,
            inotify,
            catcher: None,
            spare_since: 0,
            offered: false,
            rest_until: 0,
            rest_ms: ASK_AGAIN_MS,
        })
    }

    pub fn record(&self) -> &Record {
        &self.record
    }

    /// Descriptors to wait for. -1 is allowed in poll.
    pub fn fds(&self) -> [RawFd; 2] {
        [
            self.inotify.as_ref().map_or(-1, |(i, _)| i.as_raw_fd()),
            self.catcher.as_ref().map_or(-1, |c| c.caught.as_raw_fd()),
        ]
    }

    pub fn tick(&self) -> u64 {
        if self.inotify.is_some() {
            TICK_MS
        } else {
            TICK_WITHOUT_INOTIFY_MS
        }
    }

    /// Empty the event queue. Do it before you look at the state.
    pub fn drain_events(&mut self) {
        let touched = self.inotify.as_ref().is_some_and(|(i, w)| i.drain(*w));
        if touched {
            self.spare_since = sys::now_ms();
        }
    }

    /// New settings, or the news that the file has a mistake.
    pub fn configure(&mut self, cfg: &Config, faulty: bool) {
        self.brake.set_limits(cfg.pressure);
        self.cfg = cfg.clone();
        self.record.faulty = faulty;
        self.record.threads = cfg.threads as u16;
        let _ = self.shared.write(self.slot, &self.record);
    }

    /// While in line: say if a thread is all that is missing. Then the running
    /// builds with more than their share give one back.
    pub fn set_hungry(&mut self, hungry: bool) {
        if self.record.hungry != hungry {
            self.record.hungry = hungry;
            let _ = self.shared.write(self.slot, &self.record);
        }
    }

    /// Start to run, with the first thread. False when no thread is free.
    /// The caller holds the mutex.
    pub fn start(&mut self) -> io::Result<bool> {
        let Some(t) = self.shared.take_token(self.cfg.threads, &self.tokens) else {
            return Ok(false);
        };
        self.tokens.push(t);
        self.record.phase = Phase::Running;
        self.record.held = 1;
        self.record.hungry = false;
        let now = sys::now_ms();
        self.record.since = now;
        let first = brake::read(&self.cfg.pressure_dir);
        let on = self.shared.others(Some(self.slot)).iter().any(|(_, r)| r.braked);
        self.brake = Brake::new(self.cfg.pressure, on, now);
        self.brake.update(now, first);
        self.record.braked = self.brake.on();
        self.shared.write(self.slot, &self.record)?;
        Ok(true)
    }

    fn give_back(&mut self, bytes: usize) {
        for _ in 0..bytes {
            // The build may be faster than we are and read the byte itself.
            if !matches!((&self.fifo).read(&mut [0]), Ok(1)) {
                return;
            }
            self.drop_token();
        }
    }

    fn drop_token(&mut self) {
        if self.tokens.len() > 1 {
            // First the ones above the size of the pool.
            if let Some((i, _)) = self.tokens.iter().enumerate().max_by_key(|(_, t)| **t) {
                self.shared.drop_token(self.tokens.swap_remove(i));
            }
        }
    }

    /// Bring our part of the pool in order. Returns when to do it again, in ms,
    /// if nothing happens before.
    pub fn balance(&mut self) -> u64 {
        let mut wait = self.tick();
        let (threads, cap) = (self.cfg.threads, self.cfg.per_run);
        let begin = sys::now_ms();
        if self.brake.due(begin) {
            self.brake.update(begin, brake::read(&self.cfg.pressure_dir));
        }
        if self.brake.active() {
            wait = wait.min(brake::SAMPLE_MS);
        }
        // The pool became smaller: move our locks below its new size. What finds
        // no place there is too much, and goes when its step has ended.
        while self.tokens.iter().any(|t| *t >= threads) && self.shared.move_token(threads, &mut self.tokens) {}
        let mut caught = self.catcher.as_mut().map_or(0, Catcher::collect);
        // Each turn changes something or ends the loop; the limit is a safety net.
        for _ in 0..4 * threads.max(self.tokens.len()) + 4 {
            let others = self.shared.others(Some(self.slot));
            let share = fair_share(threads, &others);
            let now = sys::now_ms();
            let unread = sys::unread(&self.fifo);
            let held = self.tokens.len();
            let growth_wait = self.brake.growth_wait(held, cap, now);
            let view = View {
                held,
                surplus: self.tokens.iter().filter(|t| **t >= threads).count(),
                allowed: self.brake.allowed(threads, cap, others.is_empty()),
                paced: growth_wait > 0,
                unread,
                share,
                // While more is in use than a smaller pool has, nobody keeps more
                // than its share, or the build that sits above could never move.
                needy: self.shared.any_above(threads)
                    || others.iter().any(|(_, r)| r.hungry && usize::from(r.held) < share),
                wanted: others.iter().any(|(_, r)| r.hungry),
                idle: now.saturating_sub(self.spare_since) >= SPARE_MS,
                resting: now < self.rest_until,
            };
            let step = decide(&view);
            if caught > 0 {
                caught -= 1;
                if matches!(step, Step::Catch(_) | Step::Shrink(_)) {
                    self.drop_token();
                } else {
                    let _ = (&self.fifo).write(b"+");
                }
                continue;
            }
            if unread == 0 && self.offered {
                // The build took the last offer, so it is busy again.
                self.offered = false;
                self.rest_ms = ASK_AGAIN_MS;
            }
            let mut hungry = unread == 0 && !view.resting && held < view.allowed;
            // Our one thread has no place in the smaller pool: others must make room.
            hungry |= held == 1 && view.surplus == 1;
            match step {
                Step::Shrink(n) => {
                    self.give_back(n);
                    continue;
                }
                Step::Grow => {
                    if let Some(t) = self.shared.take_token(threads, &self.tokens) {
                        if matches!((&self.fifo).write(b"+"), Ok(1)) {
                            self.tokens.push(t);
                            self.spare_since = now;
                            self.offered = true;
                            self.brake.grown(now);
                            continue;
                        }
                        self.shared.drop_token(t);
                    }
                }
                Step::Catch(n) => self.catch(n),
                Step::Yield => {
                    self.give_back(1);
                    self.offered = false;
                    self.rest_until = now + self.rest_ms;
                    self.rest_ms = (self.rest_ms * 2).min(ASK_AGAIN_MAX_MS);
                    hungry = false;
                }
                Step::Rest => {
                    if unread == 1 && view.wanted {
                        wait = (self.spare_since + SPARE_MS).saturating_sub(now) + 1;
                    }
                }
            }
            if self.rest_until > now {
                wait = wait.min(self.rest_until - now + 1);
            }
            if growth_wait > 0 && unread == 0 {
                wait = wait.min(growth_wait);
            }
            let held = self.tokens.len() as u16;
            let braked = self.brake.on();
            if (self.record.held, self.record.hungry, self.record.braked) != (held, hungry, braked) {
                self.record.braked = braked;
                self.record.held = held;
                self.record.hungry = hungry;
                let _ = self.shared.write(self.slot, &self.record);
            }
            return wait;
        }
        1
    }

    fn catch(&mut self, bytes: usize) {
        if self.catcher.is_none() {
            self.catcher = Catcher::new(&self.fifo_path).ok();
        }
        if let Some(c) = &mut self.catcher {
            c.ask(bytes);
        }
    }
}

/// Threads that each read one byte from the fifo when asked.
///
/// A busy build has readers that sleep on the fifo, and the kernel hands a byte
/// that comes back to the sleeper that came first. We would never see it. So we
/// must be in that line too, and more than once: after each byte the build gets
/// in line again.
struct Catcher {
    ask: File,
    caught: File,
    asked: usize,
}

const CATCHERS: usize = 4;

impl Catcher {
    fn new(fifo: &std::path::Path) -> io::Result<Catcher> {
        let fifo = Arc::new(OpenOptions::new().read(true).write(true).open(fifo)?);
        let (wanted, ask) = sys::pipe()?;
        let (caught, tell) = sys::pipe()?;
        let (wanted, tell) = (Arc::new(wanted), Arc::new(tell));
        for _ in 0..CATCHERS {
            let (fifo, wanted, tell) = (fifo.clone(), wanted.clone(), tell.clone());
            std::thread::Builder::new().name("catcher".into()).stack_size(64 << 10).spawn(move || {
                let mut b = [0u8; 1];
                while (&*wanted).read_exact(&mut b).is_ok()
                    && (&*fifo).read_exact(&mut b).is_ok()
                    && (&*tell).write_all(&b).is_ok()
                {}
            })?;
        }
        Ok(Catcher { ask, caught, asked: 0 })
    }

    fn ask(&mut self, bytes: usize) {
        while self.asked < bytes.min(CATCHERS) && self.ask.write_all(b"?").is_ok() {
            self.asked += 1;
        }
    }

    /// How many bytes the threads have caught.
    fn collect(&mut self) -> usize {
        let n = sys::unread(&self.caught).min(self.asked);
        let read = (0..n).take_while(|_| self.caught.read_exact(&mut [0]).is_ok()).count();
        self.asked -= read;
        read
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn other(held: u16, hungry: bool) -> (usize, Record) {
        (0, Record { phase: Phase::Running, held, hungry, ..Record::default() })
    }

    #[test]
    fn shares() {
        assert_eq!(fair_share(8, &[]), 8);
        assert_eq!(fair_share(8, &[other(1, true)]), 4);
        assert_eq!(fair_share(8, &[other(2, false)]), 6);
        assert_eq!(fair_share(8, &[other(2, false), other(0, true)]), 3);
        assert_eq!(fair_share(2, &[other(1, true), other(1, true), other(1, true)]), 1);
    }

    const V: View = View {
        held: 4,
        surplus: 0,
        unread: 0,
        share: 4,
        allowed: 8,
        paced: false,
        needy: false,
        wanted: false,
        idle: false,
        resting: false,
    };

    #[test]
    fn alone_it_grows_and_keeps_one_spare() {
        assert_eq!(decide(&V), Step::Grow);
        assert_eq!(decide(&View { unread: 1, idle: true, ..V }), Step::Rest);
        assert_eq!(decide(&View { unread: 3, ..V }), Step::Shrink(2));
    }

    #[test]
    fn it_gives_way_to_a_build_with_less() {
        let v = View { needy: true, wanted: true, ..V };
        assert_eq!(decide(&v), Step::Rest);
        assert_eq!(decide(&View { held: 6, ..v }), Step::Catch(2));
        assert_eq!(decide(&View { held: 6, unread: 1, ..v }), Step::Shrink(1));
        assert_eq!(decide(&View { held: 3, ..v }), Step::Grow);
    }

    #[test]
    fn it_keeps_to_what_the_brake_allows() {
        assert_eq!(decide(&View { allowed: 4, ..V }), Step::Rest);
        assert_eq!(decide(&View { allowed: 1, ..V }), Step::Catch(3));
        assert_eq!(decide(&View { allowed: 1, held: 2, unread: 1, ..V }), Step::Shrink(1));
        assert_eq!(decide(&View { allowed: 1, held: 1, ..V }), Step::Rest);
        assert_eq!(decide(&View { paced: true, ..V }), Step::Rest);
        // The pool became smaller.
        assert_eq!(decide(&View { surplus: 2, ..V }), Step::Catch(2));
        assert_eq!(decide(&View { surplus: 1, held: 1, allowed: 1, share: 1, ..V }), Step::Rest);
        // The smaller of the two limits counts.
        let v = View { needy: true, wanted: true, held: 6, allowed: 5, ..V };
        assert_eq!(decide(&v), Step::Catch(2));
        assert_eq!(decide(&View { needy: false, ..v }), Step::Catch(1));
    }

    #[test]
    fn an_unused_offer_goes_to_others_only_if_they_want_it() {
        let v = View { unread: 1, idle: true, wanted: true, ..V };
        assert_eq!(decide(&v), Step::Yield);
        assert_eq!(decide(&View { idle: false, ..v }), Step::Rest);
        assert_eq!(decide(&View { unread: 0, resting: true, ..v }), Step::Rest);
        assert_eq!(decide(&View { unread: 0, resting: true, wanted: false, ..v }), Step::Grow);
    }
}
