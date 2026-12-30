//! The share of one build in the common pool of threads.
//!
//! Each build has its own job server, in the way of GNU make: take a byte to
//! start a step, give it back at the end. A byte goes in only after a thread of
//! the common pool was locked for it. So the bytes can get lost with the build,
//! but the threads cannot.

use std::io;

use crate::brake::{self, Brake, Heat};
use crate::config::Config;
use crate::state::{Phase, Record, Shared};
use crate::sys::{self, JobServer, Wake, Watch};

/// A thread that a build does not use for this long goes to a build that can.
const SPARE_MS: u64 = 100;
/// After that the build asks again after this time, then after twice the time ...
const ASK_AGAIN_MS: u64 = 250;
const ASK_AGAIN_MAX_MS: u64 = 2000;

/// Look at the pool this often if nothing can wake us.
const TICK_WITHOUT_WATCH_MS: u64 = 10;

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
    heat: Heat,
    record: Record,
    /// Locked threads. The first one is for the step that every build may run
    /// without reading a byte.
    tokens: Vec<usize>,
    /// Steps that run without a locked thread: the build gave its threads back
    /// while it stood still, and not all were free when it went on.
    owed: usize,
    jobs: JobServer,
    watch: Option<Watch>,
    spare_since: u64,
    offered: bool,
    rest_until: u64,
    rest_ms: u64,
}

impl<'a> Pool<'a> {
    pub fn new(shared: &'a Shared, slot: usize, record: Record, cfg: &Config) -> io::Result<Self> {
        let jobs = JobServer::new(&shared.dir, slot)?;
        // Without a watch (the user limits of inotify can be used up) we look
        // often instead.
        let watch = Watch::new(&shared.state_path(), &jobs).ok();
        Ok(Pool {
            shared,
            slot,
            cfg: cfg.clone(),
            brake: Brake::new(cfg.pressure, false, 0),
            heat: Heat::new(cfg.disk_temp),
            record,
            tokens: Vec::new(),
            owed: 0,
            jobs,
            watch,
            spare_since: 0,
            offered: false,
            rest_until: 0,
            rest_ms: ASK_AGAIN_MS,
        })
    }

    pub fn record(&self) -> &Record {
        &self.record
    }

    pub fn others(&self) -> Vec<(usize, Record)> {
        self.shared.others(Some(self.slot))
    }

    /// The value of `--jobserver-auth` for the build.
    pub fn auth(&self) -> String {
        self.jobs.auth()
    }

    /// What to wait for.
    pub fn wakes(&self) -> [Wake; 2] {
        [self.watch.as_ref().map_or(Wake::NEVER, Watch::wake), self.jobs.wake()]
    }

    pub fn tick(&self) -> u64 {
        if self.watch.is_some() {
            Watch::TICK_MS
        } else {
            TICK_WITHOUT_WATCH_MS
        }
    }

    /// Empty the event queue. Do it before you look at the state.
    pub fn drain_events(&mut self) {
        let touched = self.watch.as_ref().is_some_and(Watch::drain);
        if touched {
            self.spare_since = sys::now_ms();
        }
    }

    /// New settings, or the news that the file has a mistake.
    pub fn configure(&mut self, cfg: &Config, faulty: bool) {
        self.brake.set_limits(cfg.pressure);
        self.heat.set_limits(cfg.disk_temp);
        self.cfg = cfg.clone();
        self.record.faulty = faulty;
        self.record.threads = cfg.threads as u16;
        let _ = self.shared.write(self.slot, &self.record);
    }

    /// Look if a drive is too hot, but not more often than needed. Not while the
    /// mutex is locked: the drive itself must answer.
    pub fn look_at_heat(&mut self) {
        let (shared, slot) = (self.shared, self.slot);
        let others = || shared.others(Some(slot)).iter().any(|(_, r)| r.hot);
        self.heat.update(self.cfg.sensor_dir.as_deref(), sys::now_ms(), others);
    }

    /// Why a drive is too hot, and until when. None: it is not.
    pub fn too_hot(&self) -> Option<(String, String)> {
        self.heat.why()
    }

    /// While in line: say if a thread is all that is missing. Then the running
    /// builds with more than their share give one back.
    pub fn set_hungry(&mut self, hungry: bool) {
        if self.record.hungry != hungry {
            self.record.hungry = hungry;
            let _ = self.shared.write(self.slot, &self.record);
        }
    }

    /// While in line: it waited long enough, so it goes before the ones with `--first`
    /// that came later. The caller holds the mutex.
    pub fn set_first(&mut self) {
        if !self.record.first {
            self.record.first = true;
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
        let first = brake::read(self.cfg.pressure_dir.as_deref());
        let on = self.shared.others(Some(self.slot)).iter().any(|(_, r)| r.braked);
        self.brake = Brake::new(self.cfg.pressure, on, now);
        self.brake.update(now, first);
        self.record.braked = self.brake.on();
        self.record.hot = self.heat.on();
        self.shared.write(self.slot, &self.record)?;
        Ok(true)
    }

    fn give_back(&mut self, bytes: usize) {
        for _ in 0..bytes {
            // The build may be faster than we are and read the byte itself.
            if !self.jobs.take() {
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

    /// The build stands still now: others get its threads, all but the first.
    pub fn freeze(&mut self) {
        let mut caught = self.jobs.caught();
        while caught > 0 || self.jobs.take() {
            caught = caught.saturating_sub(1);
            self.drop_token();
        }
        while self.tokens.len() > 1 {
            self.drop_token();
            self.owed += 1;
        }
        (self.offered, self.rest_until) = (false, 0);
        (self.record.held, self.record.hungry, self.record.frozen) = (1, false, true);
        // The others measure the pressure now.
        (self.record.braked, self.record.hot) = (false, false);
        let _ = self.shared.write(self.slot, &self.record);
    }

    /// It goes on. `balance` gets the threads back.
    pub fn thaw(&mut self) {
        self.record.frozen = false;
        let _ = self.shared.write(self.slot, &self.record);
    }

    /// Steps that went on after a freeze need their threads again. For those that
    /// find none, the next bytes that come back are kept here.
    fn settle(&mut self) -> usize {
        while self.owed > 0 {
            match self.shared.take_token(self.cfg.threads, &self.tokens) {
                Some(t) => self.tokens.push(t),
                None if self.jobs.take() => {}
                None => break,
            }
            self.owed -= 1;
        }
        let caught = self.jobs.caught();
        let paid = caught.min(self.owed);
        self.owed -= paid;
        if self.owed > 0 {
            self.jobs.catch(self.owed);
        }
        caught - paid
    }

    /// Bring our part of the pool in order. Returns when to do it again, in ms,
    /// if nothing happens before.
    pub fn balance(&mut self) -> u64 {
        let mut wait = self.tick();
        let (threads, cap) = (self.cfg.threads, self.cfg.per_run);
        let begin = sys::now_ms();
        if self.brake.due(begin) {
            self.brake.update(begin, brake::read(self.cfg.pressure_dir.as_deref()));
        }
        if self.brake.active() {
            wait = wait.min(brake::SAMPLE_MS);
        }
        self.look_at_heat();
        if self.heat.active() {
            wait = wait.min(brake::HEAT_MS);
        }
        // The pool became smaller: move our locks below its new size. What finds
        // no place there is too much, and goes when its step has ended.
        while self.tokens.iter().any(|t| *t >= threads) && self.shared.move_token(threads, &mut self.tokens) {}
        let mut caught = self.settle();
        // Each turn changes something or ends the loop; the limit is a safety net.
        for _ in 0..4 * threads.max(self.tokens.len()) + 4 {
            let others = self.shared.others(Some(self.slot));
            let share = fair_share(threads, &others);
            let now = sys::now_ms();
            let unread = self.jobs.unread();
            let held = self.tokens.len();
            // While a drive is warm, a build does the same as under some pressure.
            let warm = self.heat.careful();
            let growth_wait = self.brake.growth_wait(held, if warm { 0 } else { cap }, now);
            let allowed = match self.heat.on() {
                true => 1,
                false => self.brake.allowed(threads, cap, others.is_empty() && !warm),
            };
            let view = View {
                held,
                surplus: self.tokens.iter().filter(|t| **t >= threads).count(),
                allowed,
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
                    let _ = self.jobs.put();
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
            hungry |= held == 1 && view.surplus == 1 || self.owed > 0;
            match step {
                Step::Shrink(n) => {
                    self.give_back(n);
                    continue;
                }
                Step::Grow => {
                    if let Some(t) = self.shared.take_token(threads, &self.tokens) {
                        if self.jobs.put() {
                            self.tokens.push(t);
                            self.spare_since = now;
                            self.offered = true;
                            self.brake.grown(now);
                            continue;
                        }
                        self.shared.drop_token(t);
                    }
                }
                Step::Catch(n) => self.jobs.catch(n + self.owed),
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
            let (braked, hot) = (self.brake.on(), self.heat.on());
            let old = self.record;
            if (old.held, old.hungry, old.braked, old.hot) != (held, hungry, braked, hot) {
                (self.record.braked, self.record.hot) = (braked, hot);
                self.record.held = held;
                self.record.hungry = hungry;
                let _ = self.shared.write(self.slot, &self.record);
            }
            return wait;
        }
        1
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
