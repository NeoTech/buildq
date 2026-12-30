//! `buildq top`: a live view of all builds.
//!
//! It only looks, except for two keys: `s` opens the settings and `p` pauses.
//! Both write the config file and nothing else. It reads the shared state once each second and the list of
//! processes at most each two seconds, and only while a build runs.

use std::collections::VecDeque;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Row, Sparkline, Table};
use ratatui::{Frame, Terminal};

use crate::brake::{celsius, Limits, Pressure};
use crate::config::{environment, fixed_by, Config};
use crate::panel::{After, Panel};
use crate::run::{gib, overload};
use crate::settings::{self, Live};
use crate::snapshot::{self, clean, Build, Finished, Meters, Snapshot, Steps};
use crate::status::{heat_marks, marks, percent};
use crate::sys::{self, Exit, Stops};

const REFRESH: Duration = Duration::from_secs(1);
const SCAN: Duration = Duration::from_secs(2);
const COMMAND_EACH: Duration = Duration::from_secs(5);
const COMMAND_LIMIT: Duration = Duration::from_secs(3);
/// More output than this is not read.
const COMMAND_BYTES: usize = 64 << 10;
/// One bar of a chart: the highest value in this time.
const BAR: Duration = Duration::from_secs(5);
const BARS: usize = 300;
const FINISHED: usize = 50;

const BOLD: Style = Style::new().add_modifier(Modifier::BOLD);
const DIM: Style = Style::new().add_modifier(Modifier::DIM);

/// Everything on the screen. Drawing needs nothing else.
#[derive(Clone, Default)]
struct View {
    now: Snapshot,
    /// For each build in `now`; empty when not counted yet.
    steps: Vec<Steps>,
    finished: Vec<Finished>,
    log_off: bool,
    pool: usize,
    per_run: usize,
    max_runs: usize,
    pressure: [Option<Limits>; 2],
    disk_temp: Option<Limits>,
    paused: bool,
    /// What the user must know about the settings.
    notices: Vec<String>,
    panel: Option<Panel>,
    /// A question before a pause.
    ask_pause: bool,
    /// The answer to the last key.
    message: String,
    max_load: Option<f64>,
    disk_free: Option<u64>,
    /// This system never tells the pressure on the disk.
    disk_unknown: bool,
    thread_bars: VecDeque<u64>,
    /// In tenths of a percent.
    disk_bars: VecDeque<u64>,
    /// Title and lines of the box for `top_command`.
    extra: Option<(String, Vec<String>)>,
    /// The other machines of the cluster. Empty: no box.
    machines: Vec<String>,
    home: String,
    live: bool,
}

// ---- drawing -------------------------------------------------------------------

fn tilde(path: &str, home: &str) -> String {
    if home.len() > 1 {
        path.replace(home, "~")
    } else {
        path.into()
    }
}

/// The command without what stands before it: `nice`, `env`, `A=b`, and the
/// folder of the program.
fn short(command: &str, home: &str) -> String {
    let mut rest = command.trim_start();
    loop {
        let (word, after) = rest.split_once(' ').unwrap_or((rest, ""));
        let after = after.trim_start();
        let is_setting = word
            .split_once('=')
            .is_some_and(|(n, _)| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
        // A value in quotes can contain spaces; leave that alone.
        if after.is_empty() || word.contains('\'') {
            break;
        }
        rest = match word {
            "nice" => match after.strip_prefix("-n ") {
                Some(n) => n.trim_start().split_once(' ').map_or(after, |(_, c)| c.trim_start()),
                None if after.starts_with('-') => break,
                None => after,
            },
            "env" => after,
            _ if is_setting => after,
            _ => break,
        };
    }
    let (word, after) = rest.split_once(' ').map_or((rest, None), |(w, a)| (w, Some(a)));
    let program = word.rsplit(std::path::is_separator).next().filter(|p| !p.is_empty()).unwrap_or(word);
    tilde(&after.map_or(program.into(), |a| format!("{program} {a}")), home)
}

/// Short enough for a column, with a mark where something is missing.
fn cut(text: &str, width: usize) -> String {
    if Span::raw(text).width() <= width {
        return text.into();
    }
    let mut out = String::new();
    for c in text.chars() {
        out.push(c);
        if Span::raw(out.as_str()).width() >= width {
            out.pop();
            break;
        }
    }
    out + "…"
}

fn age(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m {:02}s", secs / 60, secs % 60),
        _ => format!("{}h {:02}m", secs / 3600, secs / 60 % 60),
    }
}

/// The key, or the last part of the folder.
fn label(key: &str, folder: &str) -> String {
    if !key.is_empty() && key != "-" {
        return key.into();
    }
    Path::new(folder).file_name().map_or("-".into(), |n| n.to_string_lossy().into_owned())
}

/// In a low pane the boxes have only a line above them.
const LOW: usize = 20;

fn block(title: String, style: Style, low: bool) -> Block<'static> {
    let borders = if low { Borders::TOP } else { Borders::ALL };
    Block::new().borders(borders).border_style(style).title(title)
}

impl View {
    fn running(&self) -> Vec<(&Build, Option<&Steps>)> {
        self.now.builds.iter().enumerate().filter(|(_, b)| b.running).map(|(i, b)| (b, self.steps.get(i))).collect()
    }

    fn waiting(&self) -> Vec<&Build> {
        self.now.builds.iter().filter(|b| !b.running).collect()
    }

    fn header(&self) -> Vec<Line<'static>> {
        let gap = || Span::raw("   ");
        let bold = |s: String| Span::styled(s, BOLD);
        let runs = self.running().len();
        let [disk, memory] = self.now.pressure;
        let braked = self.now.builds.iter().any(|b| b.braked);
        let [disk_limits, memory_limits] = self.pressure;
        let over = |p: Option<Pressure>, l: Option<Limits>| matches!((p, l), (Some(p), Some(l)) if p.above_low(l));
        let brake = match self.pressure {
            _ if disk.is_none() && memory.is_none() => Span::styled("no brake: the kernel measures no pressure", DIM),
            [None, None] => Span::styled("brake switched off", DIM),
            limits if braked => {
                let why = match (over(disk, disk_limits), over(memory, memory_limits)) {
                    (true, true) => "disk and memory pressure",
                    (true, false) => "disk pressure",
                    (false, true) => "memory pressure",
                    // The brake sees a sudden load before the average does.
                    (false, false) => "sudden pressure",
                };
                Span::styled(format!("BRAKE ON: {why} ({})", marks(limits, memory)), BOLD.fg(Color::Red))
            }
            limits => Span::styled(format!("brake off ({})", marks(limits, memory)), Style::new().fg(Color::Green)),
        };
        let some = disk.and_then(Pressure::stall).map_or("-".into(), |r| format!("{:.1}%", r.some10));
        let hot = |p: Option<Pressure>, l: Option<Limits>| match (p, l) {
            (Some(p), Some(l)) if p.above_high(l) => BOLD.fg(Color::Red),
            (Some(p), Some(l)) if p.above_low(l) => BOLD.fg(Color::Yellow),
            _ => BOLD,
        };
        let disk_pressure = if self.disk_unknown {
            vec![Span::styled("disk pressure not measured on this system", DIM)]
        } else {
            vec![
                Span::raw("disk pressure some "),
                bold(some),
                Span::raw(" full "),
                Span::styled(percent(disk), hot(disk, disk_limits)),
            ]
        };
        let mut lines = Vec::new();
        if self.paused {
            let text = "PAUSED: no new build starts, running ones go on (p = go on)";
            lines.push(Line::styled(text, BOLD.fg(Color::Black).bg(Color::Yellow)));
        }
        if let Some(t) = self.now.temperature.filter(|_| self.too_hot()) {
            let text = format!("disk {}, brake ON ({})", celsius(t), heat_marks(self.disk_temp));
            lines.push(Line::styled(text, BOLD.fg(Color::Red)));
        }
        let over = overload(self.now.load, self.max_load);
        if let Some((now, limit)) = over {
            let text = format!("load {now:.1}: no second build starts until it is not above {limit}");
            lines.push(Line::styled(text, BOLD.fg(Color::Red)));
        }
        if let Some((free, needed)) = self.now.too_few {
            let text = format!("{free:.1} processors free: no second build starts until there are {needed}");
            lines.push(Line::styled(text, BOLD.fg(Color::Red)));
        }
        let load = self.now.load.map_or("-".into(), |[a, b, c]| format!("{a:.1} {b:.1} {c:.1}"));
        lines.extend(self.notices.iter().map(|n| Line::styled(n.clone(), BOLD.fg(Color::Red))));
        lines.extend([
            Line::from(vec![
                Span::styled("buildq", BOLD.fg(Color::Cyan)),
                gap(),
                Span::raw("threads "),
                bold(format!("{}/{}", self.now.threads, self.pool)),
                gap(),
                Span::raw("runs "),
                bold(format!("{runs}/{}", self.max_runs)),
                gap(),
                Span::raw("waiting "),
                bold(self.waiting().len().to_string()),
                gap(),
                Span::raw("idle "),
                bold(self.now.idle.map_or("-".into(), |n| format!("{n:.0}"))),
                gap(),
                Span::raw("load "),
                Span::styled(load, if over.is_some() { BOLD.fg(Color::Red) } else { BOLD }),
            ]),
            Line::from(
                [
                    Span::raw("memory free "),
                    bold(self.now.free.map_or("-".into(), gib)),
                    gap(),
                    Span::raw("disk free "),
                    bold(self.disk_free.map_or("-".into(), gib)),
                    gap(),
                ]
                .into_iter()
                .chain(disk_pressure)
                .collect::<Vec<_>>(),
            ),
            Line::from(
                [
                    brake,
                    gap(),
                    Span::raw("memory pressure "),
                    Span::styled(percent(memory), hot(memory, memory_limits)),
                ]
                .into_iter()
                .chain(self.temperature())
                .collect::<Vec<_>>(),
            ),
        ]);
        lines
    }

    /// What the header says about the hottest drive. Nothing without a sensor.
    fn temperature(&self) -> Vec<Span<'static>> {
        let Some(t) = self.now.temperature else { return Vec::new() };
        let color = match self.disk_temp {
            Some(_) if self.too_hot() => BOLD.fg(Color::Red),
            Some(l) if t >= l.low => BOLD.fg(Color::Yellow),
            _ => BOLD,
        };
        vec![Span::raw("   disk "), Span::styled(celsius(t), color)]
    }

    fn too_hot(&self) -> bool {
        self.now.too_hot(self.disk_temp)
    }

    fn extra_lines(&self) -> usize {
        self.extra.as_ref().map_or(0, |(_, l)| l.len().max(1))
    }

    /// Heights of: header, charts, running, waiting, machines, extra, finished,
    /// footer. 0 means that there is no room.
    fn heights(&self, height: usize) -> [usize; 8] {
        let (runs, waits) = (self.running().len(), self.waiting().len());
        let mut left = height;
        let mut take = |min: usize, want: usize| {
            let got = if left >= min { want.max(min).min(left) } else { 0 };
            left -= got;
            got
        };
        let low = height < LOW;
        let edge = if low { 1 } else { 2 };
        let one = edge + 1;
        let hot = self.too_hot() && self.now.temperature.is_some();
        let busy =
            usize::from(overload(self.now.load, self.max_load).is_some()) + usize::from(self.now.too_few.is_some());
        let lines = 3 + self.notices.len() + usize::from(self.paused) + usize::from(hot) + busy;
        let header = if low { take(1, lines) } else { take(lines + 2, lines + 2) };
        let footer = if self.live && height >= 8 { take(1, 1) } else { 0 };
        // First a little for each important box, then what it wants.
        let mut run = take(one, one);
        let mut wait = if waits > 0 { take(one, one) } else { 0 };
        let mut machines = if self.machines.is_empty() { 0 } else { take(one, one) };
        let mut extra = if self.extra.is_some() { take(one, one) } else { 0 };
        let grow = |now: &mut usize, want: usize, take: &mut dyn FnMut(usize, usize) -> usize| {
            if *now > 0 {
                *now += take(0, want.saturating_sub(*now));
            }
        };
        grow(&mut run, if runs > 0 { runs + 1 + edge } else { one }, &mut take);
        grow(&mut wait, waits + edge, &mut take);
        grow(&mut machines, self.machines.len() + edge, &mut take);
        grow(&mut extra, self.extra_lines() + edge, &mut take);
        let mut finished = take(one, edge + 3);
        let mut charts = if self.live { take(edge + 2, edge + 4) } else { 0 };
        if waits == 0 {
            wait = take(one, one);
        }
        grow(&mut finished, self.finished.len().clamp(1, 15) + edge, &mut take);
        grow(&mut charts, 12, &mut take);
        // On a screen the rest goes to the last box, so that the footer is below.
        let rest = if self.live { height } else { self.finished.len() + edge };
        grow(&mut finished, rest, &mut take);
        [header, charts, run, wait, machines, extra, finished, footer]
    }

    fn draw(&self, f: &mut Frame) {
        let area = f.area();
        let heights = self.heights(usize::from(area.height));
        let areas: [Rect; 8] = Layout::vertical(heights.map(|h| Constraint::Length(h as u16))).areas(area);
        let low = usize::from(area.height) < LOW;
        let [header, charts, running, waiting, machines, extra, finished, footer] = areas;
        let lines = Paragraph::new(self.header());
        f.render_widget(if header.height >= 5 { lines.block(Block::bordered()) } else { lines }, header);
        self.draw_charts(f, charts, low);
        self.draw_running(f, running, low);
        self.draw_waiting(f, waiting, low);
        if let Some((first, rest)) = self.machines.split_first() {
            let title = format!(" {} ", first.trim_start_matches("cluster").trim());
            let lines = rest.iter().map(|l| l.trim_start().to_string()).collect();
            self.draw_lines(f, machines, low, title, lines, "no other machine found");
        }
        if let Some((title, lines)) = &self.extra {
            let lines = lines.iter().map(|l| tilde(l, &self.home)).collect();
            self.draw_lines(f, extra, low, format!(" {title} "), lines, "no lines");
        }
        self.draw_finished(f, finished, low);
        let line = if self.ask_pause {
            Span::styled(
                " Pause: no new build starts until somebody goes on. y = yes, other key = no",
                BOLD.fg(Color::Yellow),
            )
        } else if !self.message.is_empty() {
            Span::styled(format!(" {}", self.message), BOLD.fg(Color::Yellow))
        } else {
            let pause = if self.paused { "go on" } else { "pause" };
            Span::styled(format!(" q quit · s settings · p {pause}"), DIM)
        };
        f.render_widget(Paragraph::new(line), footer);
        if let Some(p) = &self.panel {
            self.draw_panel(f, p);
        }
    }

    /// The settings, over the other boxes.
    fn draw_panel(&self, f: &mut Frame, p: &Panel) {
        let area = f.area();
        let height = (p.entries.len() + 5).min(usize::from(area.height)) as u16;
        let width = area.width.min(90);
        let area = Rect { x: area.x + (area.width - width) / 2, y: area.y + (area.height - height) / 2, width, height };
        let rows = p.entries.iter().enumerate().map(|(i, e)| {
            let new = e.new.as_deref().filter(|n| *n != e.now);
            let when = e.fixed.map_or(e.when.to_string(), |v| format!("fixed by {v}"));
            let style = if i == p.at { Style::new().add_modifier(Modifier::REVERSED) } else { Style::new() };
            Row::new([
                Span::raw(format!("{} {}", if i == p.at { ">" } else { " " }, e.name)),
                Span::raw(e.now.clone()),
                Span::styled(new.unwrap_or("").to_string(), BOLD.fg(Color::Yellow)),
                Span::styled(when, DIM),
            ])
            .style(style)
        });
        let frame = block(" Settings ".into(), Style::new().fg(Color::Cyan), false);
        let [table, message, keys]: [Rect; 3] =
            Layout::vertical([Constraint::Fill(1), Constraint::Length(1), Constraint::Length(1)])
                .areas(frame.inner(area));
        f.render_widget(Clear, area);
        f.render_widget(frame, area);
        let widths = [Constraint::Length(23), Constraint::Length(8), Constraint::Length(10), Constraint::Fill(1)];
        f.render_widget(
            Table::new(rows, widths).header(Row::new(["  setting", "now", "new", "takes effect for"]).style(DIM)),
            table,
        );
        let text = p.question.as_ref().unwrap_or(&p.message).clone();
        f.render_widget(Paragraph::new(Span::styled(text, BOLD.fg(Color::Yellow))), message);
        let help = "up/down choose · left/right or type to change · Enter save · Esc cancel";
        f.render_widget(Paragraph::new(Span::styled(help, DIM)), keys);
    }

    fn draw_charts(&self, f: &mut Frame, area: Rect, low: bool) {
        if area.is_empty() {
            return;
        }
        // An empty chart would look like a disk without work.
        let right = if self.disk_unknown { Constraint::Length(0) } else { Constraint::Fill(1) };
        let [left, right]: [Rect; 2] = Layout::horizontal([Constraint::Fill(1), right]).areas(area);
        let chart = |f: &mut Frame, area: Rect, bars: &VecDeque<u64>, top: u64, title: String, color| {
            let width = usize::from(area.width).saturating_sub(if low { 0 } else { 2 });
            let shown: Vec<u64> = bars.iter().skip(bars.len().saturating_sub(width)).copied().collect();
            // The newest bar is at the right side.
            let data: Vec<u64> = std::iter::repeat_n(0, width - shown.len()).chain(shown).collect();
            let line = Sparkline::default()
                .block(block(title, DIM, low))
                .data(data)
                .max(top.max(1))
                .style(Style::new().fg(color));
            f.render_widget(line, area);
        };
        let span = |area: Rect| age(u64::from(area.width.saturating_sub(2)) * BAR.as_secs());
        chart(f, left, &self.thread_bars, self.pool as u64, format!(" Threads, {} ", span(left)), Color::Green);
        if self.disk_unknown {
            return;
        }
        // At least to the mark of the brake, so that a small value looks small.
        let most = self.disk_bars.iter().copied().max().unwrap_or(0);
        let high = self.pressure[0].map_or(200, |l| (l.high * 10.0) as u64);
        let title = format!(" Disk pressure full, max {:.1}% ", most as f64 / 10.0);
        chart(f, right, &self.disk_bars, most.max(high), title, Color::Magenta);
    }

    fn draw_running(&self, f: &mut Frame, area: Rect, low: bool) {
        let runs = self.running();
        let title = format!(" Running ({}) ", runs.len());
        if runs.is_empty() {
            return self.draw_lines(f, area, low, title, Vec::new(), "no build runs under buildq");
        }
        let limit = |b: &Build| match (b.braked || b.hot, self.now.builds.len()) {
            (true, _) => 1,
            // A build that is alone may use the pool while the machine is quiet.
            (_, 1) => self.pool,
            _ => self.per_run,
        };
        let count = |n: usize| if n == 0 { "-".into() } else { n.to_string() };
        let room = usize::from(area.height).saturating_sub(if low { 2 } else { 3 });
        let shown = if runs.len() > room { room.saturating_sub(1) } else { room };
        let mut rows: Vec<Row> = runs
            .iter()
            .take(shown)
            .map(|(b, s)| {
                let (compiling, linking) =
                    s.map_or((String::new(), String::new()), |s| (count(s.compiling), count(s.linking)));
                let state = if b.stopped {
                    "stopped"
                } else if b.frozen {
                    "frozen"
                } else if b.braked || b.hot {
                    "braked"
                } else {
                    ""
                };
                Row::new([
                    Span::styled(cut(&label(&b.key, &b.folder), 22), BOLD),
                    Span::raw(age(b.age)),
                    Span::raw(format!("{}/{}", b.threads, limit(b))),
                    Span::raw(compiling),
                    Span::raw(linking),
                    Span::styled(state, Style::new().fg(Color::Red)),
                    Span::raw(cut(&short(&b.command, &self.home), 500)),
                ])
            })
            .collect();
        if runs.len() > shown {
            rows.push(more(runs.len() - shown));
        }
        let widths = [22, 8, 7, 9, 7, 7].map(Constraint::Length).into_iter().chain([Constraint::Fill(1)]);
        let head = Row::new(["build", "age", "threads", "compiling", "linking", "", "command"]).style(DIM);
        f.render_widget(
            Table::new(rows, widths).header(head).block(block(title, Style::new().fg(Color::Green), low)),
            area,
        );
    }

    fn draw_waiting(&self, f: &mut Frame, area: Rect, low: bool) {
        let lines = self
            .waiting()
            .iter()
            .enumerate()
            .map(|(i, b)| {
                let first = if b.first { "  first" } else { "" };
                let stopped = if b.stopped { "  stopped" } else { "" };
                let command = short(&b.command, &self.home);
                format!(
                    "{:>2}. {:<22} {:>8}{first}{stopped}  {command}",
                    i + 1,
                    cut(&label(&b.key, &b.folder), 22),
                    age(b.age)
                )
            })
            .collect::<Vec<_>>();
        self.draw_lines(f, area, low, format!(" Waiting ({}) ", lines.len()), lines, "nothing waits");
    }

    fn draw_lines(&self, f: &mut Frame, area: Rect, low: bool, title: String, lines: Vec<String>, none: &'static str) {
        let edge = if low { 1 } else { 2 };
        let room = usize::from(area.height).saturating_sub(edge);
        let width = usize::from(area.width).saturating_sub(if low { 0 } else { 2 });
        let mut out: Vec<Line> = Vec::new();
        if lines.is_empty() {
            out.push(Line::styled(none, DIM));
        }
        let shown = if lines.len() > room { room.saturating_sub(1) } else { room };
        out.extend(lines.iter().take(shown).map(|l| Line::raw(cut(l, width))));
        if lines.len() > shown {
            out.push(Line::styled(format!("… {} more", lines.len() - shown), DIM));
        }
        f.render_widget(Paragraph::new(out).block(block(title, Style::new(), low)), area);
    }

    fn draw_finished(&self, f: &mut Frame, area: Rect, low: bool) {
        let title = " Finished ".to_string();
        if self.finished.is_empty() {
            let why = if self.log_off { "the run log is switched off" } else { "nothing in the run log yet" };
            return self.draw_lines(f, area, low, title, Vec::new(), why);
        }
        let rows = self.finished.iter().take(usize::from(area.height)).map(|b| {
            let (text, color) = match b.exit {
                0 => ("ok".into(), Color::Green),
                130 | 137 | 143 => (format!("ended {}", b.exit), Color::Yellow),
                n => (format!("failed {n}"), Color::Red),
            };
            Row::new([
                Span::styled(b.at.get(11..16).map_or(String::new(), |t| format!("{t}Z")), DIM),
                Span::styled(text, Style::new().fg(color)),
                Span::raw(age(b.ran as u64)),
                Span::styled(
                    if b.waited >= 1.0 { format!("+{} wait", age(b.waited as u64)) } else { String::new() },
                    DIM,
                ),
                Span::styled(cut(&label(&b.key, &b.folder), 22), BOLD),
                Span::raw(cut(&short(&b.command, &self.home), 500)),
            ])
        });
        let widths = [6, 10, 8, 13, 22].map(Constraint::Length).into_iter().chain([Constraint::Fill(1)]);
        f.render_widget(Table::new(rows, widths).block(block(title, Style::new(), low)), area);
    }
}

fn more(n: usize) -> Row<'static> {
    Row::new([Span::styled(format!("… {n} more"), DIM)])
}

// ---- collecting ------------------------------------------------------------------

struct Collector {
    live: Live,
    view: View,
    scanned: Option<Instant>,
    scanned_pids: Vec<i32>,
    bar_since: Option<Instant>,
    log_seen: Option<(u64, std::time::SystemTime)>,
    meters: Meters,
    folder: PathBuf,
}

impl Collector {
    fn new(cfg: &Config, error: Option<&str>, live: bool) -> Self {
        let view = View {
            log_off: cfg.log.is_none(),
            home: sys::home(&environment)
                .unwrap_or_default()
                .to_string_lossy()
                .trim_end_matches(std::path::is_separator)
                .into(),
            extra: cfg.top_command.as_ref().map(|c| (cut(&clean(c), 60), vec!["...".into()])),
            live,
            ..View::default()
        };
        let folder = std::env::current_dir().unwrap_or("/".into());
        Collector {
            live: Live::new(cfg.clone(), error.map(String::from)),
            view,
            scanned: None,
            scanned_pids: Vec::new(),
            bar_since: None,
            log_seen: None,
            meters: Meters::default(),
            folder,
        }
    }

    fn refresh(&mut self) {
        if self.view.live {
            self.live.look();
        }
        let v = &mut self.view;
        let cfg = &self.live.cfg;
        (v.pool, v.per_run, v.max_runs) = (cfg.threads, cfg.per_run, cfg.max_runs);
        (v.pressure, v.disk_temp, v.paused) = (cfg.pressure, cfg.disk_temp, cfg.paused);
        v.max_load = cfg.max_load;
        v.notices = cfg.notes.clone();
        if let Some(e) = &self.live.error {
            v.notices.insert(0, format!("MISTAKE in the config file, old values stay: {}", clean(e)));
        }
        v.now = snapshot::take(cfg, &mut self.meters);
        let other = v.now.builds.iter().filter(|b| b.running && b.pool != 0 && b.pool != cfg.threads).count();
        if other > 0 {
            v.notices.push(format!("{other} running builds still use another pool size"));
        }
        v.disk_unknown = !sys::MEASURES_DISK && v.now.pressure.first().is_none_or(Option::is_none);
        v.disk_free = sys::disk_free(&self.folder);
        #[cfg(feature = "cluster")]
        {
            v.machines = crate::cluster::lines(cfg);
        }

        // Which steps run: the costly part, so not each time.
        let pids: Vec<i32> = v.now.builds.iter().map(|b| b.pid).collect();
        let old = std::mem::take(&mut v.steps);
        if !v.now.builds.iter().any(|b| b.running) {
            self.scanned_pids.clear();
        } else if self.scanned.is_none_or(|t| t.elapsed() >= SCAN) {
            v.steps = snapshot::steps(&sys::processes(), &pids);
            self.scanned = Some(Instant::now());
            self.scanned_pids = pids;
        } else {
            // Keep the old numbers with their builds.
            let known = |p: &i32| self.scanned_pids.iter().position(|o| o == p).and_then(|i| old.get(i).copied());
            v.steps = pids.iter().map(|p| known(p).unwrap_or_default()).collect();
            self.scanned_pids = pids;
        }

        if let Some(log) = &self.live.cfg.log {
            let seen = std::fs::metadata(log).ok().and_then(|m| Some((m.len(), m.modified().ok()?)));
            if seen != self.log_seen {
                v.finished = snapshot::finished(log, FINISHED);
                self.log_seen = seen;
            }
        }

        let disk =
            v.now.pressure.first().copied().flatten().and_then(Pressure::stall).map_or(0, |r| (r.avg10 * 10.0) as u64);
        let new_bar = self.bar_since.is_none_or(|t| t.elapsed() >= BAR);
        if new_bar {
            self.bar_since = Some(Instant::now());
        }
        for (bars, value) in [(&mut v.thread_bars, v.now.threads as u64), (&mut v.disk_bars, disk)] {
            match bars.back_mut() {
                Some(last) if !new_bar => *last = (*last).max(value),
                _ => bars.push_back(value),
            }
            if bars.len() > BARS {
                bars.pop_front();
            }
        }
    }

    /// A key. True: leave the view.
    fn key(&mut self, key: KeyCode) -> bool {
        self.view.message.clear();
        if let Some(mut panel) = self.view.panel.take() {
            let live = &mut self.live;
            let mut reload = || {
                live.load();
                live.cfg.clone()
            };
            match panel.key(key, &mut reload) {
                After::Stay => self.view.panel = Some(panel),
                After::Close => {}
                After::Saved => {
                    self.live.load();
                    self.view.message = "saved; the old file is config.bak".into();
                }
            }
            return false;
        }
        if std::mem::take(&mut self.view.ask_pause) {
            if matches!(key, KeyCode::Char('y' | 'Y')) {
                self.pause(true);
            }
            return false;
        }
        match key {
            KeyCode::Char('q' | 'Q') => return true,
            KeyCode::Char('s') => match Panel::open(&self.live.cfg) {
                Ok(p) => self.view.panel = Some(p),
                Err(e) => self.view.message = e,
            },
            KeyCode::Char('p') => match (fixed_by(&environment, "paused"), self.live.cfg.paused) {
                (Some(var), _) => self.view.message = format!("paused is fixed by {var}"),
                (None, true) => self.pause(false),
                (None, false) => self.view.ask_pause = true,
            },
            _ => {}
        }
        false
    }

    fn pause(&mut self, on: bool) {
        match settings::set(&self.live.cfg, "paused", if on { "on" } else { "off" }) {
            Ok(_) => drop(self.live.load()),
            Err(e) => self.view.message = e,
        }
    }

    fn set_extra(&mut self, lines: Vec<String>) {
        if let Some((_, old)) = &mut self.view.extra {
            *old = lines;
        }
    }
}

/// Run the command of the user, but not longer than the limit.
fn run_extra(command: &str, filter: &str, limit: Duration, stop: &AtomicBool) -> Vec<String> {
    let (bytes, late) = match sys::capture(command, limit, stop, COMMAND_BYTES) {
        Ok(got) => got,
        Err(e) => return vec![format!("cannot run it: {e}")],
    };
    let text = String::from_utf8_lossy(&bytes);
    // Clean before the filter, so that colour does not hide a line from it.
    let mut lines: Vec<String> =
        text.lines().map(clean).filter(|l| !l.trim().is_empty() && l.starts_with(filter)).collect();
    if late {
        lines.insert(0, format!("no end after {} s, stopped", limit.as_secs()));
    }
    lines
}

/// Runs the command again and again in its own thread, so the screen never waits.
struct Extra {
    stop: Arc<AtomicBool>,
    lines: Arc<Mutex<Option<Vec<String>>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Extra {
    fn start(command: String, filter: String) -> Extra {
        let (stop, lines) = (Arc::new(AtomicBool::new(false)), Arc::new(Mutex::new(None)));
        let (stop2, lines2) = (stop.clone(), lines.clone());
        let work = move || {
            while !stop2.load(Ordering::Relaxed) {
                let begin = Instant::now();
                let new = run_extra(&command, &filter, COMMAND_LIMIT, &stop2);
                if let Ok(mut l) = lines2.lock() {
                    *l = Some(new);
                }
                while begin.elapsed() < COMMAND_EACH && !stop2.load(Ordering::Relaxed) {
                    std::thread::park_timeout(COMMAND_EACH.saturating_sub(begin.elapsed()));
                }
            }
        };
        let thread = std::thread::Builder::new().name("top_command".into()).spawn(work).ok();
        Extra { stop, lines, thread }
    }

    fn news(&self) -> Option<Vec<String>> {
        self.lines.lock().ok()?.take()
    }
}

impl Drop for Extra {
    fn drop(&mut self) {
        // Wait for it, so that the command does not live longer than the view.
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            t.thread().unpark();
            let _ = t.join();
        }
    }
}

// ---- the two ways to use it --------------------------------------------------------

/// One picture as plain text.
pub fn once(cfg: &Config, error: Option<&str>) -> Result<String, String> {
    let mut c = Collector::new(cfg, error, false);
    c.refresh();
    if let Some(command) = &cfg.top_command {
        c.set_extra(run_extra(command, &cfg.top_filter, COMMAND_LIMIT, &AtomicBool::new(false)));
    }
    let width = std::env::var("COLUMNS").ok().and_then(|v| v.parse::<u16>().ok());
    let width = width.or_else(|| {
        let tty = std::io::stdout().is_terminal();
        tty.then(ratatui::crossterm::terminal::size)?.ok().map(|(w, _)| w)
    });
    let v = &c.view;
    let lines = v.now.builds.len() + v.machines.len() + v.extra_lines() + v.finished.len().min(10) + 30;
    let height = v.heights(lines).iter().sum::<usize>();
    let text = plain(v, width.unwrap_or(120).clamp(40, 500), height.clamp(LOW, 500) as u16)?;
    Ok(text.trim_end().to_string() + "\n")
}

fn plain(view: &View, width: u16, height: u16) -> Result<String, String> {
    let fail = |e: std::convert::Infallible| format!("cannot draw: {e}");
    let mut t = Terminal::new(TestBackend::new(width, height)).map_err(fail)?;
    t.draw(|f| view.draw(f)).map_err(fail)?;
    let mut out = String::new();
    for row in t.backend().buffer().content.chunks(usize::from(width)) {
        // A wide character fills two cells; the second one is empty text.
        let mut skip = 0;
        let mut line = String::new();
        for cell in row {
            if skip > 0 {
                skip -= 1;
                continue;
            }
            skip = Span::raw(cell.symbol()).width().saturating_sub(1);
            line += cell.symbol();
        }
        out += line.trim_end();
        out.push('\n');
    }
    Ok(out)
}

/// The live view, until q, Ctrl-C or a signal.
pub fn watch(cfg: &Config, error: Option<&str>) -> Result<Exit, String> {
    if !std::io::stdout().is_terminal() || !std::io::stdin().is_terminal() {
        return Err("top needs a terminal; use `buildq top --once`".into());
    }
    let stops = Stops::take().map_err(|e| format!("signals: {e}"))?;
    // Without its terminal, the library that reads the keys never comes back and uses a whole
    // processor, and we would not see a signal. So another thread ends the program then.
    sys::end_with_terminal().map_err(|e| format!("cannot start a thread: {e}"))?;
    // This also makes a panic restore the terminal before it prints.
    let mut terminal = ratatui::try_init().map_err(|e| format!("cannot use the terminal: {e}"))?;
    let result = watch_loop(cfg, error, &stops, &mut terminal);
    ratatui::restore();
    result
}

fn watch_loop(
    cfg: &Config,
    error: Option<&str>,
    stops: &Stops,
    terminal: &mut ratatui::DefaultTerminal,
) -> Result<Exit, String> {
    let fail = |e: std::io::Error| format!("terminal: {e}");
    let extra = cfg.top_command.clone().map(|c| Extra::start(c, cfg.top_filter.clone()));
    let mut collector = Collector::new(cfg, error, true);
    let mut next = Instant::now();
    let mut dirty = false;
    #[cfg(debug_assertions)]
    let break_down = std::env::var_os("BUILDQ_TEST_PANIC").is_some();
    loop {
        if next <= Instant::now() {
            next = Instant::now() + REFRESH;
            collector.refresh();
            dirty = true;
        }
        if let Some(lines) = extra.as_ref().and_then(Extra::news) {
            collector.set_extra(lines);
            dirty = true;
        }
        if std::mem::take(&mut dirty) {
            terminal.draw(|f| collector.view.draw(f)).map_err(fail)?;
            // So that a test can see what a mistake in this program does.
            #[cfg(debug_assertions)]
            #[allow(clippy::panic)]
            if break_down {
                panic!("a test asked for this");
            }
        }
        if let Some(exit) = stops.asked() {
            return Ok(exit);
        }
        let wait = next.saturating_duration_since(Instant::now()).min(Duration::from_millis(250));
        if !event::poll(wait).map_err(fail)? {
            continue;
        }
        match event::read().map_err(fail)? {
            Event::Key(k) if k.kind != KeyEventKind::Release => {
                let ctrl_c = k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL);
                if ctrl_c || collector.key(k.code) {
                    return Ok(Exit::with(0));
                }
                // Show the new state at once.
                next = Instant::now();
            }
            Event::Resize(..) => dirty = true,
            _ => {}
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::brake::{Level, Reading};

    fn build(pid: i32, running: bool, folder: &str, command: &str) -> Build {
        Build { pid, running, threads: 3, age: 75, folder: folder.into(), command: command.into(), ..Build::default() }
    }

    fn view(runs: usize, waits: usize) -> View {
        let r = Pressure::Stall(Reading { avg10: 2.5, total: 1, some10: 4.0 });
        let mut builds: Vec<_> =
            (0..runs).map(|i| build(i as i32 + 1, true, &format!("/h/me/run{i}"), "cargo test")).collect();
        builds.extend((0..waits).map(|i| build(i as i32 + 100, false, &format!("/h/me/wait{i}"), "cargo build")));
        let done = |exit| Finished {
            at: "2030-01-02T03:04:05Z".into(),
            waited: 3.0,
            ran: 61.0,
            exit,
            key: "-".into(),
            folder: "/h/me/done".into(),
            command: "cargo doc".into(),
        };
        View {
            steps: vec![Steps { compiling: 7, linking: 2 }; builds.len()],
            now: Snapshot {
                builds,
                threads: 9,
                free: Some(5 << 30),
                pressure: [Some(r), Some(r)],
                temperature: Some(47.8),
                load: Some([1.0, 2.0, 3.0]),
                idle: Some(14.6),
                too_few: None,
            },
            finished: vec![done(0), done(101)],
            pool: 16,
            per_run: 6,
            max_runs: 4,
            pressure: [Some(Limits { high: 20.0, low: 5.0 }); 2],
            disk_temp: Some(Limits { high: 75.0, low: 68.0 }),
            max_load: Some(32.0),
            disk_free: Some(100 << 30),
            thread_bars: (0..400).map(|i| i % 16).collect(),
            disk_bars: [0, 40, 500].into(),
            home: "/h/me".into(),
            live: true,
            ..View::default()
        }
    }

    fn at(v: &View, w: u16, h: u16) -> String {
        let text = plain(v, w, h).unwrap();
        assert_eq!(text.lines().count(), usize::from(h));
        assert!(text.lines().all(|l| Span::raw(l).width() <= usize::from(w)));
        assert!(!text.chars().any(|c| c.is_control() && c != '\n'));
        text
    }

    fn has(text: &str, all: &[&str]) {
        for a in all {
            assert!(text.contains(a), "no `{a}` in:\n{text}");
        }
    }

    #[test]
    fn a_small_pane_keeps_the_important_boxes() {
        let mut v = view(2, 1);
        v.extra = Some(("lanes".into(), (0..4).map(|i| format!("lane {i}")).collect()));
        let t = at(&v, 80, 15);
        has(&t, &["threads 9/16", "runs 2/4", "waiting 1", "full 2.5%", "brake off", "q quit"]);
        has(&t, &["run0", "run1", "3/6", "1m 15s", "Waiting (1)", "wait0", "lane 0", "lane 3"]);
        assert!(!t.contains("Finished") && !t.contains("Threads,"), "{t}");
    }

    #[test]
    fn a_big_pane_shows_everything() {
        let mut v = view(3, 2);
        v.extra = Some(("lanes".into(), vec!["lane 1: busy".into()]));
        let t = at(&v, 200, 50);
        has(&t, &["Threads, ", "Disk pressure full, max 50.0%", "compiling", "linking", "run2", "wait1"]);
        has(&t, &["lane 1: busy", "Finished", "03:04Z", "ok", "failed 101", "+3s wait", "cargo doc"]);
    }

    #[test]
    fn empty_and_strange_sizes() {
        let t = at(&View { live: true, ..View::default() }, 80, 24);
        has(&t, &["no build runs", "nothing in the run log yet", "no brake"]);
        for (w, h) in [(1, 1), (3, 2), (10, 4), (20, 9), (500, 3), (7, 200)] {
            at(&view(30, 30), w, h);
        }
    }

    #[test]
    fn a_pause_and_a_mistake_are_easy_to_see() {
        let mut v = view(1, 1);
        v.paused = true;
        v.notices = vec!["MISTAKE in the config file".into()];
        for (w, h) in [(80, 15), (200, 50)] {
            has(&at(&v, w, h), &["PAUSED: no new build starts", "MISTAKE", "p go on", "threads 9/16", "run0"]);
        }
        v.ask_pause = true;
        has(&at(&v, 80, 15), &["y = yes"]);
    }

    #[test]
    fn the_settings_fit_in_a_small_pane() {
        let mut v = view(2, 2);
        let cfg = Config { threads: 12, file: Some("/no/such/file".into()), ..test_config() };
        let mut p = Panel::open(&cfg).unwrap();
        p.message = "a message".into();
        if let Some(e) = p.entries.get_mut(0) {
            e.new = Some("7".into());
            e.fixed = None;
        }
        if let Some(e) = p.entries.get_mut(1) {
            e.fixed = Some("BUILDQ_X");
        }
        v.panel = Some(p);
        for (w, h) in [(80, 15), (200, 50)] {
            let t = at(&v, w, h);
            has(&t, &["> threads", "12       7", "min_free_memory", "running builds, in about 3 s"]);
            has(&t, &["builds that start later", "fixed by BUILDQ_X", "a message", "Esc cancel"]);
        }
        for (w, h) in [(1, 1), (20, 5), (30, 9)] {
            at(&v, w, h);
        }
    }

    fn test_config() -> Config {
        let machine = crate::config::Machine { processors: 16, memory: 64 << 30 };
        Config::build("", None, &|_| None, &machine, Some(Path::new("/h/me"))).unwrap()
    }

    #[test]
    fn many_builds_say_how_many_are_hidden() {
        let t = at(&view(30, 0), 80, 24);
        has(&t, &["Running (30)", "more"]);
    }

    #[test]
    fn long_and_wide_labels_stay_in_their_column() {
        let mut v = view(1, 1);
        for b in &mut v.now.builds {
            b.key = "漢字".repeat(100);
            b.command = "x".repeat(5000);
        }
        has(&at(&v, 80, 24), &["…", "1m 15s", "3/6"]);
    }

    #[test]
    fn commands_get_shorter() {
        for (long, want) in [
            ("nice -n 19 env A=1 B_2=/x cargo test -q", "cargo test -q"),
            ("nice /usr/bin/make all", "make all"),
            ("/h/me/bin/run.sh /h/me/a", "run.sh ~/a"),
            ("env A='b c' make", "A='b c' make"),
            ("env", "env"),
            ("nice -n", "nice -n"),
            ("", ""),
            ("a/ b", "a/ b"),
        ] {
            assert_eq!(short(long, "/h/me"), want, "{long}");
        }
    }

    #[test]
    fn the_brake_says_why() {
        let mut v = view(1, 0);
        v.now.builds.iter_mut().for_each(|b| b.braked = true);
        v.now.pressure = [Some(Pressure::Stall(Reading { avg10: 44.0, total: 0, some10: 60.0 })), None];
        has(&at(&v, 80, 15), &["BRAKE ON: disk pressure", "some 60.0%", "3/1", "braked"]);
        v.now.pressure = [Some(Pressure::Stall(Reading { avg10: 0.0, total: 0, some10: 0.0 })); 2];
        has(&at(&v, 80, 15), &["BRAKE ON: sudden pressure"]);
    }

    #[test]
    fn the_brake_for_a_hot_drive_says_the_number() {
        let mut v = view(1, 0);
        let t = at(&v, 80, 15);
        has(&t, &["memory pressure 2.5%   disk 47 C", "3/16"]);
        assert!(!t.contains("brake ON"), "{t}");
        v.now.temperature = Some(78.2);
        v.now.builds.iter_mut().for_each(|b| b.hot = true);
        has(
            &at(&v, 80, 15),
            &["disk 78 C, brake ON (on at 75 C, off below 68 C)", "brake off (on at 20%", "3/1", "braked"],
        );
        // Between the marks the builds know if it is on.
        v.now.temperature = Some(70.0);
        has(&at(&v, 80, 15), &["disk 70 C, brake ON"]);
        v.now.builds.iter_mut().for_each(|b| b.hot = false);
        assert!(!at(&v, 80, 15).contains("brake ON"));
        (v.now.temperature, v.disk_temp) = (Some(90.0), None);
        assert!(!at(&v, 80, 15).contains("brake ON"));
        v.now.temperature = None;
        assert!(!at(&v, 80, 15).contains(" C"));
    }

    #[test]
    fn a_load_above_the_limit_is_easy_to_see() {
        let mut v = view(1, 1);
        let t = at(&v, 80, 15);
        has(&t, &["load 1.0 2.0 3.0"]);
        assert!(!t.contains("no second build"), "{t}");
        v.now.load = Some([50.26, 40.0, 30.0]);
        has(&at(&v, 80, 15), &["load 50.3: no second build starts until it is not above 32", "load 50.3 40.0 30.0"]);
        v.max_load = None;
        assert!(!at(&v, 80, 15).contains("no second build"));
        v.now.too_few = Some((2.25, 6));
        has(
            &at(&v, 80, 24),
            &[
                "2.2 processors free: no second build starts until there are 6",
                "idle 15   load 50.3 40.0 30.0",
                "brake off",
            ],
        );
        (v.now.load, v.max_load) = (None, Some(32.0));
        has(&at(&v, 80, 15), &["load -"]);
    }

    #[test]
    fn a_system_with_levels_and_without_disk_pressure_says_so() {
        let mut v = view(1, 0);
        v.disk_unknown = true;
        for (level, want) in [
            (Level::Normal, "memory pressure normal"),
            (Level::Warning, "memory pressure warning"),
            (Level::Critical, "memory pressure critical"),
        ] {
            v.now.pressure = [None, Some(Pressure::Level(level))];
            let t = at(&v, 140, 50);
            has(&t, &["disk pressure not measured on this system", "on while the memory level is critical", want]);
            assert!(!t.contains("Disk pressure") && !t.contains('%'), "{t}");
        }
        v.now.builds.iter_mut().for_each(|b| b.braked = true);
        has(&at(&v, 140, 50), &["BRAKE ON: memory pressure"]);
    }

    #[test]
    fn the_command_box_cleans_filters_and_stops_what_hangs() {
        let go = AtomicBool::new(false);
        let run = |c: &str, f: &str, ms| run_extra(c, f, Duration::from_millis(ms), &go);
        // The same for sh and for cmd.
        let (red, hang, limit, endless, sleep) = if cfg!(windows) {
            let hang = vec!["echo a& ping -n 100 127.0.0.1 >nul", "echo a& start /b ping -n 100 127.0.0.1"];
            let red = "echo lane 1: \x1b[31mred\x1b[0m& echo other& echo \x1b]0;x\x07lane 2";
            (red, hang, 2, "for /l %i in (0,0,1) do @echo a", "ping -n 100 127.0.0.1 >nul")
        } else {
            let hang = vec![
                "echo a; sleep 100",
                "echo a; sleep 100 & exit 0",
                "echo a; trap '' TERM; while :; do sleep 1; done",
            ];
            let red = "printf 'lane 1: \\033[31mred\\033[0m\\nother\\n\\033]0;x\\007lane 2\\n'";
            (red, hang, 0, "yes a", "sleep 100")
        };
        assert_eq!(run(red, "lane", 30_000), ["lane 1: red", "lane 2"]);
        // The limit also holds when a process in the background keeps the output open.
        for c in hang {
            let begin = Instant::now();
            let late = format!("no end after {limit} s, stopped");
            assert_eq!(run(c, "a", limit * 1000 + 300), [late, "a".into()], "{c}");
            assert!(begin.elapsed() < Duration::from_secs(20));
        }
        // Endless output ends too.
        assert!(run(endless, "", 30_000).len() < COMMAND_BYTES);
        // Leaving the view does not wait for the limit.
        let begin = Instant::now();
        let extra = Extra::start(sleep.into(), String::new());
        std::thread::sleep(Duration::from_millis(100));
        drop(extra);
        assert!(begin.elapsed() < COMMAND_LIMIT);
    }
}
