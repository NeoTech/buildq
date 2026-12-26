//! The brake: how many threads one build may hold, by the pressure on the disk
//! and the memory.
//!
//! Linux measures pressure (PSI) in /proc/pressure: the share of time in which
//! all work stood still because it waited for the disk or for memory. macOS only
//! tells one of three levels for the memory.
//!
//! A drive that gets too hot slows itself down until nothing moves. So there is
//! also a brake for its temperature (`Heat`).

use std::collections::VecDeque;
use std::path::Path;

use crate::sys;

/// `avg10` of the kernel needs many seconds to show a sudden load. So we also
/// look at the raw counter over this time.
const WINDOW_MS: u64 = 2000;
/// Time between two looks.
pub const SAMPLE_MS: u64 = 250;
/// Careful growth: one more thread in this time.
const PACE_MS: u64 = 200;
/// Time between two looks at the temperature. It changes slowly.
pub const HEAT_MS: u64 = 5000;
/// After the brake was on, a build stays careful for this long.
const CAREFUL_MS: u64 = 60_000;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limits {
    /// Percent, or degrees Celsius. The brake goes on at `high` and off below `low`.
    pub high: f64,
    pub low: f64,
}

/// One reading of a pressure file, mostly the `full` line.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Reading {
    pub avg10: f64,
    /// Microseconds of standstill since boot.
    pub total: u64,
    /// `avg10` of the `some` line: at least one task waited. Only for show.
    pub some10: f64,
}

/// What a system says about its memory when it does not measure a time.
#[derive(Clone, Copy, Debug, PartialEq)]
#[allow(dead_code)] // Linux makes no levels.
pub enum Level {
    Normal,
    Warning,
    Critical,
}

/// One look at the pressure.
#[derive(Clone, Copy, Debug, PartialEq)]
#[allow(dead_code)] // Linux makes no levels.
pub enum Pressure {
    /// The share of time in which work stood still.
    Stall(Reading),
    Level(Level),
}

impl Pressure {
    /// The two marks are for percent. A level has its own: from a warning on
    /// builds are careful, and the brake is on while it is critical.
    pub fn above_low(self, limits: Limits) -> bool {
        match self {
            Pressure::Stall(r) => r.avg10 >= limits.low,
            Pressure::Level(l) => l != Level::Normal,
        }
    }

    #[cfg_attr(not(feature = "tui"), allow(dead_code))]
    pub fn above_high(self, limits: Limits) -> bool {
        match self {
            Pressure::Stall(r) => r.avg10 >= limits.high,
            Pressure::Level(l) => l == Level::Critical,
        }
    }

    pub fn stall(self) -> Option<Reading> {
        match self {
            Pressure::Stall(r) => Some(r),
            Pressure::Level(_) => None,
        }
    }
}

fn parse(text: &str) -> Option<Reading> {
    let field = |line: &str, name: &str| {
        let line = text.lines().find_map(|l| l.strip_prefix(line))?;
        line.split_whitespace().find_map(|w| w.strip_prefix(name)?.strip_prefix('=')?.parse::<f64>().ok())
    };
    let avg10 = field("full ", "avg10").filter(|v| v.is_finite())?;
    let some10 = field("some ", "avg10").filter(|v| v.is_finite()).unwrap_or(0.0);
    Some(Reading { avg10, total: field("full ", "total")? as u64, some10 })
}

/// Disk and memory; None for what the system does not measure. The tests bring
/// their own files.
pub fn read(dir: Option<&Path>) -> [Option<Pressure>; 2] {
    dir.map_or_else(sys::pressure, read_files)
}

/// Files in the format of Linux. None where there is no such file.
pub fn read_files(dir: &Path) -> [Option<Pressure>; 2] {
    ["io", "memory"].map(|f| parse(&std::fs::read_to_string(dir.join(f)).ok()?).map(Pressure::Stall))
}

/// The temperature of the hottest drive, in degrees Celsius. `dir` is for tests.
fn temperature(dir: Option<&Path>) -> Option<f64> {
    dir.map_or_else(sys::disk_temperature, read_sensors)
}

/// A folder in the format of /sys/class/hwmon. NVMe drives have the name `nvme`
/// there, SATA drives `drivetemp` (when that module is loaded). A drive without a
/// sensible value does not count.
pub fn read_sensors(dir: &Path) -> Option<f64> {
    let one = |sensor: &Path| {
        let read = |f: &str| std::fs::read_to_string(sensor.join(f)).ok();
        if !matches!(read("name")?.trim(), "nvme" | "drivetemp") {
            return None;
        }
        // In thousandths of a degree.
        let v = read("temp1_input")?.trim().parse::<i64>().ok()? as f64 / 1000.0;
        (v > 0.0 && v <= 120.0).then_some(v)
    };
    std::fs::read_dir(dir).ok()?.flatten().filter_map(|e| one(&e.path())).reduce(f64::max)
}

/// Looks at the temperature, but not too often.
#[derive(Default)]
pub struct Thermometer {
    looked: Option<u64>,
    value: Option<f64>,
}

impl Thermometer {
    pub fn read(&mut self, dir: Option<&Path>, now: u64) -> Option<f64> {
        if self.looked.is_none_or(|t| now >= t + HEAT_MS) {
            self.looked = Some(now);
            self.value = temperature(dir);
        }
        self.value
    }
}

/// The brake for a hot drive. While it is on, a build gets no new threads, and no
/// new build starts beside another one.
pub struct Heat {
    limits: Option<Limits>,
    meter: Thermometer,
    value: Option<f64>,
    on: bool,
    careful_until: u64,
    careful: bool,
}

impl Heat {
    pub fn new(limits: Option<Limits>) -> Heat {
        Heat { limits, meter: Thermometer::default(), value: None, on: false, careful_until: 0, careful: false }
    }

    pub fn set_limits(&mut self, limits: Option<Limits>) {
        self.limits = limits;
    }

    pub fn active(&self) -> bool {
        self.limits.is_some()
    }

    /// Call it as often as you like. `others`: is this brake on in another build?
    pub fn update(&mut self, dir: Option<&Path>, now: u64, others: impl FnOnce() -> bool) {
        let value = if self.active() { self.meter.read(dir, now) } else { None };
        self.judge(value, now, others);
    }

    fn judge(&mut self, value: Option<f64>, now: u64, others: impl FnOnce() -> bool) {
        self.value = value;
        // No value: never hold a build back for something that we cannot see.
        let above_low = match (value, self.limits) {
            (Some(v), Some(l)) => {
                self.on = v >= l.high || (v >= l.low && (self.on || others()));
                v >= l.low
            }
            _ => {
                self.on = false;
                false
            }
        };
        if self.on {
            self.careful_until = now + CAREFUL_MS;
        }
        self.careful = above_low || now < self.careful_until;
    }

    pub fn on(&self) -> bool {
        self.on
    }

    /// It is warm, or the brake was on a short time ago.
    pub fn careful(&self) -> bool {
        self.careful
    }

    /// Why and until when, for people. None while the brake is off.
    pub fn why(&self) -> Option<(String, String)> {
        let (v, l) = (self.value.filter(|_| self.on)?, self.limits?);
        Some((format!("disk {}, brake ON", celsius(v)), format!("below {} C", l.low)))
    }
}

/// Without the rest: 74.9 is not yet 75.
pub fn celsius(v: f64) -> String {
    format!("{} C", v.floor())
}

pub struct Brake {
    /// For the disk and for the memory.
    limits: [Option<Limits>; 2],
    /// Which of the two the kernel measures.
    measured: [bool; 2],
    history: VecDeque<(u64, [Option<Pressure>; 2])>,
    on: [bool; 2],
    /// The pressure is above the low mark, or the brake was on a short time ago.
    careful: bool,
    careful_until: u64,
    next_growth: u64,
}

impl Brake {
    /// `on`: the brake of another build is on already.
    pub fn new(limits: [Option<Limits>; 2], on: bool, now: u64) -> Brake {
        Brake {
            limits,
            measured: [true; 2],
            history: VecDeque::new(),
            on: [on; 2],
            careful: on,
            careful_until: if on { now + CAREFUL_MS } else { 0 },
            next_growth: 0,
        }
    }

    /// New limits count at the next reading.
    pub fn set_limits(&mut self, limits: [Option<Limits>; 2]) {
        self.limits = limits;
    }

    pub fn active(&self) -> bool {
        self.limits.iter().zip(self.measured).any(|(l, m)| l.is_some() && m)
    }

    pub fn on(&self) -> bool {
        self.active() && self.on.contains(&true)
    }

    /// Is it time for a new reading?
    pub fn due(&self, now: u64) -> bool {
        self.active() && self.history.back().is_none_or(|(t, _)| now >= t + SAMPLE_MS)
    }

    pub fn update(&mut self, now: u64, new: [Option<Pressure>; 2]) {
        while self.history.get(1).is_some_and(|(t, _)| t + WINDOW_MS <= now) {
            self.history.pop_front();
        }
        let old = self.history.front().copied();
        self.history.push_back((now, new));
        self.measured = new.map(|r| r.is_some());
        let mut above_low = false;
        for (i, ((r, limits), on)) in new.iter().zip(self.limits).zip(&mut self.on).enumerate() {
            // No reading: never hold a build back for something that we cannot see.
            let (Some(r), Some(limits)) = (r, limits) else {
                *on = false;
                continue;
            };
            let Pressure::Stall(r) = r else {
                // A level is no average, so there is nothing to smooth.
                *on = r.above_high(limits);
                above_low |= r.above_low(limits);
                continue;
            };
            let mut v = r.avg10;
            if let Some((t, Some(o))) = old.map(|(t, o)| (t, o.get(i).copied().flatten().and_then(Pressure::stall))) {
                // Too short a time would make a small hiccup look large.
                let ms = now.saturating_sub(t);
                if ms >= WINDOW_MS / 2 {
                    v = v.max(r.total.saturating_sub(o.total) as f64 / ms as f64 / 10.0);
                }
            }
            *on = v >= limits.high || (*on && v >= limits.low);
            above_low |= v >= limits.low;
        }
        if self.on() {
            self.careful_until = now + CAREFUL_MS;
        }
        self.careful = above_low || now < self.careful_until;
    }

    /// The most threads that a build may hold now. `cap` is the setting for one
    /// build; only a build that is alone, on a quiet machine, may go above it.
    pub fn allowed(&self, threads: usize, cap: usize, alone: bool) -> usize {
        match (self.on(), alone && self.active() && !self.careful) {
            (true, _) => 1,
            (_, true) => threads,
            _ => cap.min(threads),
        }
    }

    /// 0: a build with `held` threads may take one more now. Else: wait so long.
    pub fn growth_wait(&self, held: usize, cap: usize, now: u64) -> u64 {
        if self.careful || held >= cap {
            self.next_growth.saturating_sub(now)
        } else {
            0
        }
    }

    pub fn grown(&mut self, now: u64) {
        self.next_growth = now + PACE_MS;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const L: [Option<Limits>; 2] = [Some(Limits { high: 20.0, low: 5.0 }); 2];

    fn stall(avg10: f64, total: u64) -> Option<Pressure> {
        Some(Pressure::Stall(Reading { avg10, total, some10: 0.0 }))
    }

    fn avg(v: f64) -> [Option<Pressure>; 2] {
        [stall(v, 0), None]
    }

    #[test]
    fn the_hottest_drive_counts_and_nonsense_does_not() {
        let dir = std::env::temp_dir().join(format!("buildq sensors {}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(read_sensors(&dir), None);
        let sensor = |n: usize, name: &str, value: Option<&str>| {
            let d = dir.join(format!("hwmon{n}"));
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("name"), format!("{name}\n")).unwrap();
            if let Some(v) = value {
                std::fs::write(d.join("temp1_input"), v).unwrap();
            }
            read_sensors(&dir)
        };
        // The processor may be as hot as it likes.
        assert_eq!(sensor(0, "k10temp", Some("95000\n")), None);
        for bad in ["", "hot", "0\n", "-5000\n", "120001\n", "99999999999999999999\n"] {
            assert_eq!(sensor(1, "nvme", Some(bad)), None, "{bad}");
        }
        assert_eq!(sensor(2, "nvme", None), None);
        assert_eq!(sensor(3, "nvme", Some("42850\n")), Some(42.85));
        assert_eq!(sensor(4, "drivetemp", Some("61000\n")), Some(61.0));
        assert_eq!(sensor(5, "nvme", Some("50000\n")), Some(61.0));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_hot_drive_puts_the_brake_on_until_it_is_cool() {
        let limits = Some(Limits { high: 75.0, low: 68.0 });
        let mut h = Heat::new(limits);
        let mut now = 0;
        let mut look = |h: &mut Heat, v: Option<f64>, others: bool| {
            now += HEAT_MS;
            h.judge(v, now, || others);
            (h.on(), h.careful())
        };
        assert_eq!(look(&mut h, Some(60.0), false), (false, false));
        assert_eq!(look(&mut h, Some(74.9), false), (false, true));
        assert_eq!(look(&mut h, Some(75.0), false), (true, true));
        assert_eq!(h.why().unwrap(), ("disk 75 C, brake ON".into(), "below 68 C".into()));
        assert_eq!(look(&mut h, Some(68.0), false), (true, true));
        assert_eq!(look(&mut h, Some(67.9), true), (false, true));
        assert!(h.why().is_none());
        for _ in 0..12 {
            look(&mut h, Some(50.0), false);
        }
        assert!(!h.careful());
        // Between the marks, a new build does as the others do.
        assert_eq!(look(&mut h, Some(70.0), true), (true, true));
        // A sensor that is gone, or the setting `off`, never holds a build back.
        assert!(!look(&mut h, None, true).0);
        assert!(look(&mut h, Some(80.0), false).0);
        h.set_limits(None);
        assert!(!look(&mut h, Some(80.0), true).0);
    }

    #[test]
    fn the_thermometer_does_not_look_too_often() {
        let mut t = Thermometer { looked: Some(1000), value: Some(50.0) };
        let nowhere = Some(Path::new("/no such folder"));
        assert_eq!(t.read(nowhere, 1000 + HEAT_MS - 1), Some(50.0));
        assert_eq!(t.read(nowhere, 1000 + HEAT_MS), None);
    }

    #[test]
    fn a_critical_level_puts_the_brake_on_and_a_warning_makes_careful() {
        let level = |l| [None, Some(Pressure::Level(l))];
        let mut b = Brake::new(L, false, 0);
        b.update(0, level(Level::Normal));
        assert_eq!((b.on(), b.allowed(24, 8, true)), (false, 24));
        b.update(250, level(Level::Warning));
        assert_eq!((b.on(), b.allowed(24, 8, true)), (false, 8));
        b.update(500, level(Level::Critical));
        assert_eq!((b.on(), b.allowed(24, 8, true)), (true, 1));
        // A machine can stay at the warning for hours: builds go on, but carefully.
        b.update(750, level(Level::Warning));
        assert_eq!((b.on(), b.allowed(24, 8, true), b.growth_wait(3, 8, 0)), (false, 8, 0));
        b.update(1000, level(Level::Normal));
        assert_eq!(b.allowed(24, 8, true), 8);
        b.update(62_000, level(Level::Normal));
        assert_eq!(b.allowed(24, 8, true), 24);
        // Switched off for the memory: the level does not count.
        b.set_limits([L[0], None]);
        b.update(62_250, level(Level::Critical));
        assert!(!b.on());
    }

    #[test]
    fn reads_the_format_of_the_kernel() {
        let t = "some avg10=9.00 avg60=1.00 avg300=0.00 total=9\nfull avg10=2.50 avg60=1.00 avg300=0.00 total=77\n";
        assert_eq!(parse(t), Some(Reading { avg10: 2.5, total: 77, some10: 9.0 }));
        for bad in ["", "full", "full avg10=x total=1", "full avg10=NaN total=1", "some avg10=1.00 total=1"] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn two_limits_so_that_it_does_not_swing() {
        let mut b = Brake::new(L, false, 0);
        for (i, (level, on)) in [(0.0, false), (19.0, false), (20.0, true), (6.0, true), (4.9, false), (19.0, false)]
            .into_iter()
            .enumerate()
        {
            b.update(i as u64 * 250, avg(level));
            assert_eq!(b.on(), on, "{level}");
        }
    }

    #[test]
    fn disk_and_memory_have_their_own_limits() {
        let r = |v| stall(v, 0);
        let limits = [Some(Limits { high: 40.0, low: 30.0 }), Some(Limits { high: 10.0, low: 2.0 })];
        let mut b = Brake::new(limits, false, 0);
        for (i, (disk, memory, on)) in
            [(35.0, 0.0, false), (0.0, 12.0, true), (25.0, 3.0, true), (25.0, 1.0, false), (41.0, 0.0, true)]
                .into_iter()
                .enumerate()
        {
            b.update(i as u64 * 250, [r(disk), r(memory)]);
            assert_eq!(b.on(), on, "{disk} {memory}");
        }
        // Without limits for the disk only the memory counts, from the next reading on.
        b.set_limits([None, limits[1]]);
        b.update(1250, [r(99.0), r(0.0)]);
        assert!(!b.on() && b.active());
    }

    #[test]
    fn the_counter_shows_a_sudden_load_before_avg10_does() {
        let mut b = Brake::new(L, false, 0);
        // From 1 s on, half of the time is lost; avg10 stays low.
        let mut seen = None;
        for t in (0..4000).step_by(250) {
            let lost = u64::saturating_sub(t, 1000) * 500;
            b.update(t, [stall(1.0, 5_000_000 + lost), None]);
            if b.on() && seen.is_none() {
                seen = Some(t);
            }
        }
        assert!(seen.is_some_and(|t| t <= 2000), "{seen:?}");
    }

    #[test]
    fn who_may_hold_how_much() {
        let mut b = Brake::new(L, false, 0);
        b.update(0, avg(0.0));
        assert_eq!((b.allowed(24, 8, true), b.allowed(24, 8, false)), (24, 8));
        b.update(250, avg(7.0));
        assert_eq!((b.allowed(24, 8, true), b.allowed(24, 8, false)), (8, 8));
        b.update(500, avg(30.0));
        assert_eq!((b.allowed(24, 8, true), b.allowed(24, 8, false)), (1, 1));
        // After the brake a lone build stays at the cap for a minute.
        b.update(750, avg(0.0));
        assert_eq!(b.allowed(24, 8, true), 8);
        b.update(61_000, avg(0.0));
        assert_eq!(b.allowed(24, 8, true), 24);
    }

    #[test]
    fn growth_is_paced_above_the_cap_and_under_pressure() {
        let mut b = Brake::new(L, false, 0);
        b.update(0, avg(0.0));
        b.grown(1000);
        assert_eq!((b.growth_wait(3, 8, 1000), b.growth_wait(8, 8, 1000)), (0, 200));
        assert_eq!(b.growth_wait(8, 8, 1200), 0);
        b.update(1000, avg(7.0));
        assert_eq!(b.growth_wait(3, 8, 1050), 150);
    }

    #[test]
    fn without_readings_or_limits_there_is_no_brake() {
        let mut b = Brake::new(L, true, 0);
        b.update(0, [None, None]);
        assert!(!b.on());
        let mut b = Brake::new([None; 2], true, 0);
        b.update(0, avg(99.0));
        assert!(!b.on() && !b.due(9999));
        // Nothing says that the machine is quiet.
        assert_eq!(b.allowed(24, 8, true), 8);
    }
}
