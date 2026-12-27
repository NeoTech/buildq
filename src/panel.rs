//! The settings window of `buildq top`. Only what the keys do; the drawing is in
//! `top.rs`, the file in `settings.rs`.

use ratatui::crossterm::event::KeyCode;

use crate::config::{environment, fixed_by, Config, Machine, LOADS, TEMPERATURES};
use crate::settings::{value, Book, Failed, SETTINGS};

#[derive(Clone)]
pub struct Entry {
    pub name: &'static str,
    pub when: &'static str,
    pub step: usize,
    pub now: String,
    pub new: Option<String>,
    /// The variable that fixes the value.
    pub fixed: Option<&'static str>,
}

#[derive(Clone)]
pub struct Panel {
    book: Book,
    pub entries: Vec<Entry>,
    pub at: usize,
    /// The next digit goes to the end of the value, not in its place.
    typing: bool,
    pub message: String,
    processors: usize,
    /// Asks before the save.
    pub question: Option<String>,
}

#[derive(Debug, PartialEq)]
pub enum After {
    Stay,
    Close,
    Saved,
}

impl Panel {
    pub fn open(cfg: &Config) -> Result<Panel, String> {
        let entries = SETTINGS
            .iter()
            .map(|s| Entry {
                name: s.name,
                when: s.when,
                step: s.step,
                now: value(cfg, s.name),
                new: None,
                fixed: fixed_by(&environment, s.name),
            })
            .collect();
        Ok(Panel {
            book: Book::open(cfg)?,
            entries,
            at: 0,
            typing: false,
            message: String::new(),
            processors: Machine::here().processors,
            question: None,
        })
    }

    /// `reload` gives the settings as they are in the file now.
    pub fn key(&mut self, key: KeyCode, reload: &mut dyn FnMut() -> Config) -> After {
        if self.question.take().is_some() {
            if matches!(key, KeyCode::Char('y' | 'Y')) {
                return self.save(reload);
            }
            self.message = "not saved".into();
            return After::Stay;
        }
        self.message.clear();
        let last = self.entries.len().saturating_sub(1);
        match key {
            KeyCode::Esc => return After::Close,
            KeyCode::Up => (self.at, self.typing) = (self.at.saturating_sub(1), false),
            KeyCode::Down => (self.at, self.typing) = ((self.at + 1).min(last), false),
            KeyCode::Left => self.step(false),
            KeyCode::Right => self.step(true),
            KeyCode::Char(c) if c.is_ascii_digit() || "%.ofkmgtOFKMGT".contains(c) => self.write(|v| v.push(c)),
            KeyCode::Backspace => {
                self.typing = true;
                self.write(|v| {
                    v.pop();
                });
            }
            KeyCode::Enter => return self.enter(reload),
            _ => {}
        }
        After::Stay
    }

    fn write(&mut self, change: impl Fn(&mut String)) {
        let typing = std::mem::replace(&mut self.typing, true);
        let Some(e) = self.entries.get_mut(self.at) else { return };
        if let Some(var) = e.fixed {
            self.message = format!("{} is fixed by {var}", e.name);
            return;
        }
        let mut v = if typing { e.new.take().unwrap_or(e.now.clone()) } else { String::new() };
        change(&mut v);
        if v.len() <= 10 {
            e.new = Some(v);
        }
    }

    /// The value that a setting would have after a save.
    fn number(&self, name: &str) -> Option<f64> {
        let e = self.entries.iter().find(|e| e.name == name)?;
        e.new.as_ref().unwrap_or(&e.now).trim_end_matches('%').parse().ok()
    }

    fn step(&mut self, up: bool) {
        self.typing = false;
        let Some(e) = self.entries.get(self.at) else { return };
        let threads = self.number("threads").unwrap_or(1.0);
        let text = e.new.as_ref().unwrap_or(&e.now);
        let new = if e.name == "min_free_memory" {
            step_size(text, up)
        } else {
            let partner = |a: &str, b: &str| self.number(&e.name.replace(a, b));
            let (least, most) = match e.name {
                "threads" => (1.0, self.processors as f64),
                "max_threads_per_run" | "max_runs" => (1.0, threads),
                "processors_per_run" | "min_free_processors" => (1.0, self.processors as f64),
                "max_load" => (*LOADS.start(), self.processors as f64 * 4.0),
                "disk_temp_high" => {
                    (partner("_high", "_low").unwrap_or(*TEMPERATURES.start()) + 1.0, *TEMPERATURES.end())
                }
                "disk_temp_low" => {
                    (*TEMPERATURES.start(), partner("_low", "_high").unwrap_or(*TEMPERATURES.end()) - 1.0)
                }
                n if n.ends_with("_high") => (partner("_high", "_low").unwrap_or(1.0) + 1.0, 100.0),
                _ => (1.0, partner("_low", "_high").unwrap_or(101.0) - 1.0),
            };
            let step = e.step as f64;
            let v = match text.trim_end_matches('%').parse::<f64>() {
                // To the next full step: 7, 10, 15.
                Ok(v) if up => ((v / step).floor() + 1.0) * step,
                Ok(v) => ((v / step).ceil() - 1.0) * step,
                // `off`, or something half typed.
                Err(_) => most,
            };
            v.min(most).max(least).to_string()
        };
        let step_typing = |v: &mut String| v.clone_from(&new);
        self.write(step_typing);
        self.typing = false;
    }

    fn changes(&self) -> Vec<(&'static str, String)> {
        let new = |e: &Entry| Some((e.name, e.new.clone().filter(|n| *n != e.now)?));
        self.entries.iter().filter_map(new).collect()
    }

    fn enter(&mut self, reload: &mut dyn FnMut() -> Config) -> After {
        let changes = self.changes();
        if changes.is_empty() {
            return After::Close;
        }
        let before: usize =
            self.entries.iter().find(|e| e.name == "threads").and_then(|e| e.now.parse().ok()).unwrap_or(0);
        let after = changes.iter().find(|(n, _)| *n == "threads").and_then(|(_, v)| v.parse::<usize>().ok());
        if let Some(after) = after.filter(|a| *a > 0 && a * 2 < before) {
            self.question = Some(format!("Lower threads from {before} to {after}? y = yes, other key = no"));
            return After::Stay;
        }
        self.save(reload)
    }

    fn save(&mut self, reload: &mut dyn FnMut() -> Config) -> After {
        match self.book.save(&self.changes()) {
            Ok(()) => After::Saved,
            Err(Failed::Other(e)) => {
                self.message = e;
                After::Stay
            }
            Err(Failed::Changed) => {
                let text = "changed by somebody else: loaded again, nothing saved";
                match Panel::open(&reload()) {
                    Ok(new) => *self = Panel { at: self.at, message: text.into(), ..new },
                    Err(e) => self.message = e,
                }
                After::Stay
            }
        }
    }
}

/// Whole GiB; below one it is off.
fn step_size(text: &str, up: bool) -> String {
    let gib = text
        .strip_suffix(['G', 'g'])
        .and_then(|v| v.parse::<f64>().ok())
        .or_else(|| text.strip_suffix(['M', 'm']).and_then(|v| Some(v.parse::<f64>().ok()? / 1024.0)))
        .unwrap_or(0.0);
    let new = if up { gib.floor() + 1.0 } else { gib.ceil() - 1.0 };
    if new < 1.0 {
        "off".into()
    } else {
        format!("{new}G")
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn load(path: &Path) -> Config {
        let text = std::fs::read_to_string(path).unwrap();
        let machine = Machine { processors: 16, memory: 32 << 30 };
        Config::build(&text, Some(path.into()), &|_| None, &machine, Some(Path::new("/h"))).unwrap()
    }

    fn panel(name: &str, text: &str) -> (Panel, PathBuf) {
        let dir = std::env::temp_dir().join(format!("buildq-panel-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config");
        std::fs::write(&path, text).unwrap();
        let mut p = Panel::open(&load(&path)).unwrap();
        // The tests do not depend on this machine or its variables.
        p.processors = 16;
        p.entries.iter_mut().for_each(|e| e.fixed = None);
        (p, path)
    }

    fn keys(p: &mut Panel, path: &Path, keys: &[KeyCode]) -> After {
        keys.iter().map(|k| p.key(*k, &mut || load(path))).last().unwrap()
    }

    fn typed(text: &str) -> Vec<KeyCode> {
        text.chars().map(KeyCode::Char).collect()
    }

    use KeyCode::{Backspace, Down, Enter, Esc, Left, Right, Up};

    #[test]
    fn arrows_change_in_sensible_steps_inside_the_limits() {
        let (mut p, path) = panel("arrows", "threads = 2\nmax_runs = 1\nmin_free_memory = 1500M\n");
        let new = |p: &Panel, i: usize| p.entries[i].new.clone().unwrap();
        keys(&mut p, &path, &[Left, Left, Left]);
        assert_eq!(new(&p, 0), "1");
        keys(&mut p, &path, &[Right; 30]);
        assert_eq!(new(&p, 0), "16");
        // disk_pressure_high from 20, then low from 5
        keys(&mut p, &path, &[Down, Down, Right]);
        assert_eq!(new(&p, 2), "25");
        keys(&mut p, &path, &[Left; 9]);
        assert_eq!(new(&p, 2), "6");
        keys(&mut p, &path, &[Down, Right, Right]);
        assert_eq!(new(&p, 3), "5");
        // disk_temp_high from 75, then low from 68
        keys(&mut p, &path, &[Down, Down, Down, Right]);
        assert_eq!((p.at, new(&p, 6)), (6, "76".into()));
        keys(&mut p, &path, &[Left; 20]);
        assert_eq!(new(&p, 6), "69");
        keys(&mut p, &path, &[Right; 60]);
        assert_eq!(new(&p, 6), "110");
        keys(&mut p, &path, &[Down]);
        keys(&mut p, &path, &[Left; 60]);
        assert_eq!(new(&p, 7), "20");
        keys(&mut p, &path, &[Down, Down, Right]);
        assert_eq!((p.at, new(&p, 9)), (9, "2G".into()));
        keys(&mut p, &path, &[Left, Left]);
        assert_eq!(new(&p, 9), "off");
        // max_load from 32, on 16 processors
        keys(&mut p, &path, &[Down, Right]);
        assert_eq!((p.at, new(&p, 10)), (10, "33".into()));
        keys(&mut p, &path, &[Right; 60]);
        assert_eq!(new(&p, 10), "64");
        keys(&mut p, &path, &[Left; 80]);
        assert_eq!(new(&p, 10), "1");
        // From `off` to all 16 processors.
        keys(&mut p, &path, &[Down, Left]);
        assert_eq!((p.at, new(&p, 11)), (11, "16".into()));
        // min_free_processors from 1, because the one build has at most 2 threads.
        keys(&mut p, &path, &[Down, Right]);
        assert_eq!((p.at, new(&p, 12)), (12, "2".into()));
        assert_eq!(keys(&mut p, &path, &[Esc]), After::Close);
        assert!(std::fs::read_to_string(&path).unwrap().contains("threads = 2\n"), "Esc writes nothing");
    }

    #[test]
    fn typing_replaces_the_value_and_enter_saves() {
        let (mut p, path) = panel("typing", "threads = 2 # mine\nmax_runs = 1\n");
        keys(&mut p, &path, &[Up, Right, Right]);
        keys(&mut p, &path, &typed("1x"));
        assert_eq!(p.entries[0].new.as_deref(), Some("1"));
        keys(&mut p, &path, &[Backspace, KeyCode::Char('2')]);
        assert_eq!(p.entries[0].new.as_deref(), Some("2"));
        keys(&mut p, &path, &[Down, Down]);
        keys(&mut p, &path, &typed("off"));
        assert_eq!(keys(&mut p, &path, &[Enter]), After::Saved);
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "threads = 2 # mine\nmax_runs = 1\ndisk_pressure_high = off\n");
        // A wrong value stays in the window with the reason.
        let (mut p, path) = panel("typing", "threads = 2\n");
        keys(&mut p, &path, &[Down]);
        assert_eq!(keys(&mut p, &path, &[KeyCode::Char('9'), Enter]), After::Stay);
        assert!(p.message.contains("more than threads"), "{}", p.message);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "threads = 2\n");
    }

    #[test]
    fn it_asks_before_less_than_half() {
        // 1 is less than half of 4, whatever this machine has.
        let (mut p, path) = panel("ask", "threads = 4\n");
        assert_eq!(keys(&mut p, &path, &[KeyCode::Char('1'), Enter]), After::Stay);
        assert!(p.question.as_ref().unwrap().contains("from 4 to 1"));
        assert_eq!(keys(&mut p, &path, &[Enter]), After::Stay);
        assert_eq!((p.question.is_some(), p.message.as_str()), (false, "not saved"));
        assert_eq!(keys(&mut p, &path, &[Enter, KeyCode::Char('y')]), After::Saved);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "threads = 1\n");
    }

    #[test]
    fn two_windows_do_not_lose_a_change() {
        let (mut a, path) = panel("two", "threads = 2\n");
        let mut b = a.clone();
        assert_eq!(keys(&mut a, &path, &[Down, Down, Right, Enter]), After::Saved);
        assert_eq!(keys(&mut b, &path, &[KeyCode::Char('1'), Enter]), After::Stay);
        assert!(b.message.contains("changed by somebody else"), "{}", b.message);
        assert_eq!(b.entries[2].now, "25");
        b.entries.iter_mut().for_each(|e| e.fixed = None);
        assert_eq!(keys(&mut b, &path, &[Up, Up, KeyCode::Char('1'), Enter]), After::Saved);
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "threads = 1\ndisk_pressure_high = 25\n");
    }

    #[test]
    fn a_value_from_a_variable_cannot_be_changed() {
        let (mut p, path) = panel("fixed", "threads = 2\n");
        p.entries[0].fixed = Some("BUILDQ_THREADS");
        keys(&mut p, &path, &[Right]);
        assert!(p.entries[0].new.is_none() && p.message.contains("BUILDQ_THREADS"));
        assert_eq!(keys(&mut p, &path, &[Enter]), After::Close);
    }
}
