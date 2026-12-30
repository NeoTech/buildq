//! `buildq --status`.

use std::fmt::Write;

use crate::brake::{celsius, Level, Limits, Pressure};
use crate::config::Config;
use crate::idle::Idle;
use crate::run::{gib, overload};
use crate::snapshot::{self, Build, Meters};
use crate::sys;

pub fn text(cfg: &Config, error: Option<&str>) -> String {
    let mut meters = Meters::default();
    while meters.processors.look(cfg) == Idle::NotYet {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let now = snapshot::take(cfg, &mut meters);
    let lines = |running: bool| {
        let mut out = String::new();
        let these: Vec<&Build> = now.builds.iter().filter(|b| b.running == running).collect();
        for b in &these {
            let _ = write!(out, "  pid {:<8} {}", b.pid, clock(b.age));
            if running {
                let _ = write!(out, "  threads {}", b.threads);
            }
            if b.first {
                out += "  first";
            }
            if !b.key.is_empty() {
                let _ = write!(out, "  key {}", b.key);
            }
            if b.faulty {
                out += "  keeps old settings";
            }
            if b.stopped {
                out += "  stopped";
            }
            if b.frozen {
                out += "  frozen";
            }
            let _ = writeln!(out, "  {}", b.command);
        }
        (these.len(), out)
    };
    let ((runs, run_lines), (waits, wait_lines)) = (lines(true), lines(false));
    let on = if now.builds.iter().any(|b| b.braked) { "ON, no new threads, no second build starts" } else { "off" };
    let pressure = match (cfg.pressure, now.pressure) {
        (_, [None, None]) => "not measured by this kernel, so there is no brake".into(),
        (limits, [io, memory]) => {
            let disk = if io.is_none() { sys::no_effect("disk_pressure_high") } else { None };
            let disk = disk.map_or(percent(io), |_| "not measured on this system".into());
            let brake = match limits {
                [None, None] => "switched off".into(),
                _ => format!("{on} ({})", marks(limits, memory)),
            };
            format!("disk {disk}, memory {}; brake {brake}", percent(memory))
        }
    };
    let heat = match (now.temperature, cfg.disk_temp) {
        (None, _) if sys::no_effect("disk_temp_high").is_some() => "not measured on this system".into(),
        (None, _) => "no sensor of a drive found, so there is no brake for it".into(),
        (Some(t), None) => format!("disk {}, brake switched off", celsius(t)),
        (Some(t), limits) => {
            let on = if now.too_hot(limits) { "ON, no new threads and no second build" } else { "off" };
            format!("disk {}, brake {on} ({})", celsius(t), heat_marks(limits))
        }
    };
    let load = match (now.load, cfg.max_load) {
        (None, _) => "not measured on this system".into(),
        (Some([l, ..]), None) => format!("{l:.1}, no limit"),
        (Some([l, ..]), Some(limit)) => {
            let over =
                if overload(now.load, cfg.max_load).is_some() { "TOO HIGH, no second build starts; " } else { "" };
            format!("{l:.1}, {over}a new build waits above {limit}")
        }
    };
    let idle = match (now.idle, cfg.min_free_processors) {
        (None, _) => "not measured on this system".into(),
        (Some(n), None) => format!("{n:.1} processors, no limit"),
        (Some(n), Some(least)) => {
            let few = if now.too_few.is_some() { "TOO FEW, no second build starts; " } else { "" };
            format!("{n:.1} processors, {few}a new build beside others needs {least}")
        }
    };
    let mut notes = String::new();
    if cfg.paused {
        notes += "PAUSED   no new build starts\n";
    }
    if let Some(e) = error {
        let _ = writeln!(notes, "MISTAKE  in the config file: {e}; running builds keep their old values");
    }
    for n in &cfg.notes {
        let _ = writeln!(notes, "note     {n}");
    }
    if cfg.guard.is_some() {
        notes += "guard    on: code of people who are not in guard_trusted runs only with --box\n";
    }
    let other = now.builds.iter().filter(|b| b.running && b.pool != 0 && b.pool != cfg.threads).count();
    if other > 0 {
        let _ = writeln!(
            notes,
            "note     {other} running builds use another pool size (not yet noticed, or fixed by a variable)"
        );
    }
    let free = now.free.map_or("unknown".into(), gib);
    #[cfg(feature = "cluster")]
    let machines: String = crate::cluster::lines(cfg).iter().map(|l| format!("{l}\n")).collect();
    #[cfg(not(feature = "cluster"))]
    let machines = "";
    format!(
        "{notes}threads  {} of {} in use, at most {} for one build while others run or wait\n\
         memory   {free} available, a new build needs {}\npressure {pressure}\nheat     {heat}\n\
         load     {load}\n\
         idle     {idle}\n\
         running  {runs} of at most {}\n{run_lines}waiting  {waits}\n{wait_lines}{machines}",
        now.threads,
        cfg.threads,
        cfg.per_run,
        gib(cfg.min_free),
        cfg.max_runs,
    )
}

/// When the brake goes on and off. `now` is the pressure of the memory.
pub fn marks([disk, memory]: [Option<Limits>; 2], now: Option<Pressure>) -> String {
    if let Some(Pressure::Level(_)) = now {
        return memory.map_or("off for the memory", |_| "on while the memory level is critical").into();
    }
    let show = |l: Option<Limits>| l.map_or("off".into(), |l| format!("on at {}%, off below {}%", l.high, l.low));
    if disk == memory {
        return show(disk);
    }
    format!("disk {}; memory {}", show(disk), show(memory))
}

pub fn heat_marks(limits: Option<Limits>) -> String {
    limits.map_or("off".into(), |l| format!("on at {} C, off below {} C", l.high, l.low))
}

pub fn percent(p: Option<Pressure>) -> String {
    match p {
        None => "unknown".into(),
        Some(Pressure::Stall(r)) => format!("{:.1}%", r.avg10),
        Some(Pressure::Level(Level::Normal)) => "normal".into(),
        Some(Pressure::Level(Level::Warning)) => "warning".into(),
        Some(Pressure::Level(Level::Critical)) => "critical".into(),
    }
}

pub fn clock(secs: u64) -> String {
    format!("{}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
}
