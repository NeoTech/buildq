//! How many processors have nothing to do. The numbers are those of the whole
//! machine, so test programs, containers and compile servers are in them too.

use std::collections::VecDeque;

use crate::config::Config;
use crate::sys::{self, ProcessorTimes};

/// Look at the counters this often.
const LOOK_MS: u64 = 250;
/// Give no value from a shorter time: one short step would decide it.
const LEAST_MS: u64 = 1000;
/// The value is the mean of this time.
const WINDOW_MS: u64 = 5000;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Idle {
    /// Not measured here.
    Unknown,
    /// Only a moment more until there is a value.
    NotYet,
    Processors(f64),
}

/// The first look gives no value, because the counters run since the machine started.
#[derive(Default)]
pub struct Meter {
    history: VecDeque<(u64, ProcessorTimes)>,
}

impl Meter {
    /// Call it as often as you like.
    pub fn look(&mut self, cfg: &Config) -> Idle {
        let now = sys::now_ms();
        if self.history.back().is_none_or(|(t, _)| now >= t + LOOK_MS) {
            self.add(now, processor_times(cfg));
        }
        self.value()
    }

    fn add(&mut self, now: u64, times: Option<ProcessorTimes>) {
        let Some(times) = times else {
            self.history.clear();
            return;
        };
        self.history.push_back((now, times));
        // The oldest one that stays is at least as old as the window.
        while self.history.get(1).is_some_and(|(t, _)| now >= t + WINDOW_MS) {
            self.history.pop_front();
        }
    }

    fn value(&self) -> Idle {
        let (Some((begin, old)), Some((end, new))) = (self.history.front(), self.history.back()) else {
            return Idle::Unknown;
        };
        if end - begin < LEAST_MS {
            return Idle::NotYet;
        }
        between(old, new).map_or(Idle::Unknown, Idle::Processors)
    }
}

/// The mean from one look to the next. None: the counters stood still or make no sense.
fn between(old: &ProcessorTimes, new: &ProcessorTimes) -> Option<f64> {
    let all = new.all.checked_sub(old.all).filter(|n| *n > 0)?;
    // The time of waiting for the disk may go back a little.
    let idle = new.idle.saturating_sub(old.idle).min(all);
    Some(idle as f64 / all as f64 * new.processors as f64)
}

fn processor_times(cfg: &Config) -> Option<ProcessorTimes> {
    match &cfg.procstat {
        None => sys::processor_times(),
        Some(file) => sys::processor_lines(&std::fs::read_to_string(file).ok()?),
    }
}

/// What is free and what a new build needs, if that is not there. `young` builds
/// have just begun, and do not show in the numbers yet.
pub fn too_few(idle: Idle, needed: Option<usize>, young: usize) -> Option<(f64, usize)> {
    let (Idle::Processors(free), Some(needed)) = (idle, needed) else { return None };
    let needed = needed.saturating_mul(1 + young);
    (free < needed as f64).then_some((free, needed))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(all: u64, idle: u64) -> Option<ProcessorTimes> {
        Some(ProcessorTimes { processors: 8, all, idle })
    }

    #[test]
    fn a_value_needs_a_second_and_forgets_what_is_old() {
        let mut m = Meter::default();
        assert_eq!(m.value(), Idle::Unknown);
        m.add(0, at(1000, 500));
        assert_eq!(m.value(), Idle::NotYet);
        m.add(999, at(1700, 1200));
        assert_eq!(m.value(), Idle::NotYet);
        // From here on all processors are busy.
        m.add(1000, at(1800, 1300));
        assert_eq!(m.value(), Idle::Processors(8.0));
        m.add(2000, at(2600, 1300));
        assert_eq!(m.value(), Idle::Processors(4.0));
        m.add(6000, at(5800, 1300));
        assert_eq!(m.value(), Idle::Processors(0.0));
        assert_eq!(m.history.len(), 3);
    }

    #[test]
    fn numbers_that_make_no_sense_are_no_value() {
        let mut m = Meter::default();
        m.add(0, at(1000, 500));
        m.add(2000, at(1000, 500));
        assert_eq!(m.value(), Idle::Unknown, "the counters stand still");
        m.add(3000, at(10, 5));
        assert_eq!(m.value(), Idle::Unknown, "the counters went back");
        m.add(4000, None);
        assert_eq!(m.value(), Idle::Unknown);
        m.add(5000, at(1000, 500));
        m.add(6000, at(1800, 400));
        assert_eq!(m.value(), Idle::Processors(0.0), "only the idle time went back");
    }

    #[test]
    fn a_build_that_has_just_begun_counts_too() {
        let free = Idle::Processors(5.5);
        assert_eq!(too_few(free, Some(5), 0), None);
        assert_eq!(too_few(free, Some(6), 0), Some((5.5, 6)));
        assert_eq!(too_few(free, Some(5), 1), Some((5.5, 10)));
        assert_eq!(too_few(free, None, 3), None);
        assert_eq!(too_few(Idle::Unknown, Some(6), 0), None);
    }
}
