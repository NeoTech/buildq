//! Runs the real program with small stand-in builds.
//!
//! The tests do not measure time. The stand-in builds write `+` and `-` lines
//! to one log, so the order of the lines shows how many steps ran at once. A
//! step that must see others beside it waits for them (and gives up late).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use std::fs;
#[cfg(unix)]
use std::io::Read;
use std::io::Write;
#[cfg(unix)]
use std::os::fd::FromRawFd;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

mod system;
use system::{alive, chain, end_of, keeper, kill_hard, output_of, stand_in, ticks, was_killed_hard};
#[cfg(unix)]
use system::{child_of, open_files, server, signal};

const LATE: Duration = Duration::from_secs(60);

/// A stand-in build. It has one worker that needs no byte, like every client of
/// a job server, and starts one more step for each byte that it reads.
/// steps.sh NAME STEPS PEAK [WAIT]: a step ends when NAME had PEAK steps at
/// once. With a long WAIT it sleeps in read(), as cargo does.
const STEPS: &str = r#"#!/bin/bash
name=$1 steps=$2 peak=$3
exec 3<>"${CARGO_MAKEFLAGS##*fifo:}"
next=0
# Two claims of one step at the same time: only one may win. With -C, bash opens a new file with O_EXCL.
claim() { while ((next < steps)); do (set -C; : >"$DIR/$name.$((next))") 2>/dev/null; local r=$?; ((next++)); ((r == 0)) && return 0; done; return 1; }
full() { awk -v n="$name" -v p="$peak" '$2 == n { c += ($1 == "+") ? 1 : -1; if (c >= p) f = 1 } END { exit !f }' "$DIR/log"; }
step() {
    echo "+ $name $BASHPID" >>"$DIR/log"
    for ((t = 0; t < 600; t++)); do full && break; sleep 0.05; done
    sleep 0.03
    echo "- $name $BASHPID" >>"$DIR/log"
}
(while claim; do step; done) &
# Like cargo, it does not wait for a byte when no work is left.
while [ ! -e "$DIR/$name.$((steps - 1))" ]; do
    # Look at the byte, not at the status: bash 5.2 can take a byte and still say "timeout".
    read -r -n1 -t "${4:-0.1}" -u3
    [ -n "$REPLY" ] || continue
    claim || { printf + >&3; break; }
    (step; printf + >&3) &
done
wait
"#;

struct Lab {
    dir: PathBuf,
    env: Vec<(String, String)>,
}

struct Kill(Child);

impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Lab {
    fn new(name: &str) -> Lab {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("config"), "threads = 4\nmax_threads_per_run = 4\nmax_runs = 4\nmin_free_memory = off\n")
            .unwrap();
        fs::create_dir_all(dir.join("pressure")).unwrap();
        fs::write(dir.join("log"), "").unwrap();
        let lab = Lab { dir, env: Vec::new() };
        if cfg!(target_os = "linux") {
            lab.script("steps.sh", STEPS);
        }
        lab.pressure("io", 0.0);
        lab.pressure("memory", 0.0);
        lab
    }

    /// The machine is busy with other things, so the tests bring their own numbers.
    fn pressure(&self, what: &str, full: f64) {
        let line = |n| format!("{n} avg10={full:.2} avg60=0.00 avg300=0.00 total=5\n");
        let new = self.dir.join("pressure/new");
        fs::write(&new, line("some") + &line("full")).unwrap();
        fs::rename(new, self.dir.join("pressure").join(what)).unwrap();
    }

    /// A drive with this temperature, in the format of /sys/class/hwmon.
    fn heat(&self, celsius: u32) {
        let drive = self.dir.join("sensors/hwmon0");
        fs::create_dir_all(&drive).unwrap();
        fs::write(drive.join("name"), "nvme\n").unwrap();
        fs::write(drive.join("new"), format!("{celsius}000\n")).unwrap();
        fs::rename(drive.join("new"), drive.join("temp1_input")).unwrap();
    }

    /// A load average in the format of /proc/loadavg. Without it, no load is known.
    fn load(&self, minute: f64) {
        let new = self.dir.join("load.new");
        fs::write(&new, format!("{minute:.2} 1.00 1.00 3/900 4242\n")).unwrap();
        fs::rename(new, self.dir.join("load")).unwrap();
    }

    /// Forget the steps that have ended, so that `peak` begins again from now.
    fn peak_from_here(&self, mut act: impl FnMut()) -> i32 {
        let lines = self.read("log").lines().count();
        act();
        let log = self.read("log");
        let (mut now, mut most) = (0, 0);
        for (i, l) in log.lines().enumerate() {
            now += if l.starts_with('+') { 1 } else { -1 };
            if i >= lines {
                most = most.max(now);
            }
        }
        most
    }

    /// Wait until ten steps in a row had at most `peak` at once.
    ///
    /// The status alone is not enough: it does not count a thread that lies in the
    /// pipe between two steps. A busy build may take that one again a few times
    /// before buildq gets it. After this, the build must stay at `peak`.
    fn comes_down_to(&self, peak: i32) {
        let count = || self.read("log").matches('+').count();
        until(&format!("at most {peak} at once"), || {
            let begun = count();
            self.peak_from_here(|| until("more steps", || count() >= begun + 10)) <= peak
        });
    }

    fn set(mut self, k: &str, v: impl ToString) -> Lab {
        self.env.push((k.into(), v.to_string()));
        self
    }

    fn script(&self, name: &str, text: &str) -> String {
        let p = self.dir.join(name);
        fs::write(&p, text).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        p.display().to_string()
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_buildq"));
        for (k, _) in std::env::vars().filter(|(k, _)| {
            k.starts_with("BUILDQ_")
                || k.starts_with("RUSTC")
                || k.starts_with("CARGO") && k != "CARGO_HOME"
                || k.contains("MAKEFLAGS")
        }) {
            c.env_remove(k);
        }
        c.args(args)
            .env("DIR", &self.dir)
            .env("BUILDQ_CONFIG", self.dir.join("config"))
            .env("BUILDQ_DIR", self.dir.join("state"))
            .env("BUILDQ_PRESSURE_DIR", self.dir.join("pressure"))
            // Without `heat` there is no drive.
            .env("BUILDQ_SENSOR_DIR", self.dir.join("sensors"))
            .env("BUILDQ_LOADAVG", self.dir.join("load"))
            // Without `Processors` nothing is known about them.
            .env("BUILDQ_PROCSTAT", self.dir.join("stat"))
            .env("BUILDQ_LOG", self.dir.join("runs.log"))
            .envs(self.env.iter().cloned())
            .stdin(Stdio::null());
        c
    }

    fn start(&self, args: &[&str]) -> Kill {
        Kill(self.cmd(args).spawn().unwrap())
    }

    /// The stand-in build with these arguments. The bash of macOS is too old for
    /// STEPS, and Windows has no named pipe that it could read.
    fn build(&self, args: &[&str]) -> Kill {
        if cfg!(target_os = "linux") {
            let script = self.dir.join("steps.sh").display().to_string();
            self.start(&[&[&*script], args].concat())
        } else {
            let program = stand_in().display().to_string();
            self.start(&[&[&*program, "steps"], args].concat())
        }
    }

    fn steps(&self, name: &str, steps: usize, peak: usize) -> Kill {
        self.build(&[name, &steps.to_string(), &peak.to_string()])
    }

    fn run(&self, args: &[&str]) -> Output {
        output_of(self.cmd(args).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap())
    }

    fn sh(&self, text: &str) -> Kill {
        self.start(&["sh", "-c", text])
    }

    fn status(&self) -> String {
        String::from_utf8(self.run(&["--status"]).stdout).unwrap()
    }

    fn until_status(&self, want: &str) {
        until(&format!("`{want}` in the status"), || self.status().contains(want));
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.dir.join(name)).unwrap_or_default()
    }

    fn has(&self, name: &str) -> bool {
        self.dir.join(name).exists()
    }

    fn touch(&self, name: &str) {
        fs::write(self.dir.join(name), "").unwrap();
    }

    /// The most steps at once, of one build or of all.
    fn peak(&self, name: Option<&str>) -> i32 {
        let (mut now, mut most) = (0, 0);
        for l in self.read("log").lines() {
            let mut w = l.split(' ');
            let sign = if w.next() == Some("+") { 1 } else { -1 };
            if name.is_none() || w.next() == name {
                now += sign;
                most = most.max(now);
            }
        }
        most
    }

    /// Processes of the steps that have begun.
    #[cfg(unix)]
    fn step_pids(&self) -> Vec<i32> {
        let log = self.read("log");
        log.lines().filter(|l| l.starts_with('+')).map(|l| l.rsplit(' ').next().unwrap().parse().unwrap()).collect()
    }
}

fn until(what: &str, mut ok: impl FnMut() -> bool) {
    let begin = Instant::now();
    while !ok() {
        assert!(begin.elapsed() < LATE, "never happened: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn ok(k: &mut Kill) {
    let s = end_of(&mut k.0);
    assert!(s.success(), "{s}");
}

// ---- the pool ------------------------------------------------------------------

#[test]
fn one_build_alone_gets_all_threads() {
    let lab = Lab::new("alone");
    ok(&mut lab.steps("a", 12, 4));
    assert_eq!(lab.peak(None), 4);
}

#[test]
fn two_three_and_four_builds_stay_inside_the_pool() {
    for n in 2..=4 {
        let lab = Lab::new(&format!("limit-{n}"));
        let mut builds: Vec<_> = (0..n).map(|i| lab.steps(&format!("b{i}"), 15, 1)).collect();
        builds.iter_mut().for_each(ok);
        assert_eq!(lab.read("log").matches('+').count(), 15 * n, "{}", lab.read("log"));
        let peak = lab.peak(None);
        assert!((2..=4).contains(&peak), "{peak} steps at once, {n} builds");
    }
}

#[test]
fn a_busy_build_gives_threads_to_a_later_one() {
    let lab = Lab::new("fair");
    let _a = lab.build(&["a", "100000", "4", "600"]);
    until("a uses all", || lab.peak(Some("a")) == 4);
    // Two of the four threads are the fair share of b.
    ok(&mut lab.steps("b", 6, 2));
    assert!(lab.peak(Some("b")) >= 2);
    assert_eq!(lab.peak(None), 4);
}

#[test]
fn an_idle_build_leaves_its_threads_to_the_others() {
    let lab = Lab::new("idle");
    // It never reads a byte, so it uses one thread.
    let _idle = lab.sh("touch $DIR/up; exec sleep 600");
    until("the idle one runs", || lab.has("up"));
    ok(&mut lab.steps("b", 12, 3));
    assert_eq!(lab.peak(None), 3);
}

#[test]
fn one_build_keeps_to_its_limit_unless_it_is_alone_on_a_quiet_machine() {
    let lab = Lab::new("cap").set("BUILDQ_MAX_THREADS_PER_RUN", 2);
    // Alone and quiet: it grows over the limit.
    ok(&mut lab.steps("alone", 12, 4));
    assert_eq!(lab.peak(None), 4);
    // Two at once: each has at most 2. The first waits for the second.
    fs::write(lab.dir.join("log"), "").unwrap();
    let _idle = lab.sh("touch $DIR/up; exec sleep 600");
    until("the other one runs", || lab.has("up"));
    ok(&mut lab.steps("b", 20, 2));
    assert_eq!(lab.peak(None), 2);
    drop(_idle);
    lab.until_status("running  0");
    // Alone, but there is some pressure (between the two marks).
    fs::write(lab.dir.join("log"), "").unwrap();
    lab.pressure("io", 10.0);
    ok(&mut lab.steps("c", 20, 2));
    assert_eq!(lab.peak(None), 2);
}

#[test]
fn a_lone_build_gives_way_when_a_second_one_comes() {
    let lab = Lab::new("cap-late").set("BUILDQ_MAX_THREADS_PER_RUN", 2);
    let _a = lab.build(&["a", "100000", "4", "600"]);
    until("a uses all", || lab.peak(None) == 4);
    // The second one wants nothing, but a must go down to its limit.
    let _b = lab.sh("exec sleep 600");
    lab.until_status("running  2");
    lab.until_status("threads  3 of 4");
    lab.comes_down_to(2);
    let begun = lab.read("log").matches('+').count();
    let peak = lab.peak_from_here(|| until("more steps", || lab.read("log").matches('+').count() > begun + 20));
    assert!(peak <= 2, "{peak}");
}

#[test]
fn pressure_brakes_a_running_build_and_lets_it_go_again() {
    for what in ["io", "memory"] {
        let lab = Lab::new(&format!("brake-{what}"));
        // Steps follow each other without a gap, as when a build only links.
        let _a = lab.build(&["a", "100000", "4", "600"]);
        until("it uses all", || lab.peak(None) == 4);
        assert!(lab.status().contains("brake off"));
        let steps = |n| {
            let begun = lab.read("log").matches('+').count();
            until("more steps", || lab.read("log").matches('+').count() >= begun + n);
        };
        lab.pressure(what, 60.0);
        lab.until_status("brake ON");
        lab.until_status("threads  1 of 4");
        lab.comes_down_to(1);
        // It goes on, with its own one thread, also between the two marks.
        assert_eq!(lab.peak_from_here(|| steps(10)), 1);
        lab.pressure(what, 10.0);
        assert_eq!(lab.peak_from_here(|| steps(15)), 1);
        assert!(lab.status().contains("brake ON"));
        lab.pressure(what, 1.0);
        lab.until_status("brake off");
        settled(&lab, "threads  4 of 4");
    }
}

#[test]
fn no_second_build_starts_while_the_disk_cannot_follow() {
    let lab = Lab::new("brake-second");
    lab.pressure("io", 60.0);
    // Alone it starts.
    let mut a = lab.sh("until [ -e $DIR/go ]; do sleep 0.02; done");
    lab.until_status("brake ON, no new threads, no second build starts");
    let err = lab.dir.join("err");
    let mut b = lab.cmd(&["true"]);
    let mut b = Kill(b.stderr(fs::File::create(&err).unwrap()).spawn().unwrap());
    let want = "buildq: waiting: the disk or the memory cannot follow: a new build waits until the brake is off";
    until("the reason", || lab.read("err").contains(want));
    assert!(lab.status().contains("running  1"), "{}", lab.status());
    lab.pressure("io", 1.0);
    ok(&mut b);
    lab.touch("go");
    ok(&mut a);
}

#[test]
fn a_hot_drive_brakes_a_running_build_and_lets_it_go_again() {
    let lab = Lab::new("heat");
    lab.heat(60);
    let _a = lab.build(&["a", "100000", "4", "600"]);
    until("it uses all", || lab.peak(None) == 4);
    assert!(lab.status().contains("disk 60 C, brake off"), "{}", lab.status());
    lab.heat(80);
    lab.until_status("threads  1 of 4");
    assert!(lab.status().contains("disk 80 C, brake ON"), "{}", lab.status());
    lab.comes_down_to(1);
    // Between the two marks it stays on, also after the build has looked again.
    lab.heat(70);
    std::thread::sleep(Duration::from_secs(6));
    assert!(lab.status().contains("disk 70 C, brake ON"), "{}", lab.status());
    assert_eq!(lab.peak_from_here(|| more_steps(&lab, "a", 10)), 1);
    lab.heat(60);
    lab.until_status("brake off (on at 75 C");
    settled(&lab, "threads  4 of 4");
}

#[test]
fn while_a_drive_is_hot_one_build_runs_and_the_next_one_waits() {
    let lab = Lab::new("heat-queue");
    lab.heat(80);
    let wait = |n: u32| lab.sh(&format!("until [ -e $DIR/go{n} ]; do sleep 0.02; done"));
    // Alone it starts, or nothing would ever go on.
    let mut a = wait(1);
    lab.until_status("running  1");
    let mut b = wait(2);
    lab.until_status("waiting  1");
    std::thread::sleep(Duration::from_secs(1));
    let status = lab.status();
    assert!(status.contains("running  1") && status.contains("waiting  1"), "{status}");
    // Still hot: the next one gets its turn when the first one has ended.
    lab.touch("go1");
    ok(&mut a);
    lab.until_status("running  1");
    lab.until_status("waiting  0");
    let mut c = wait(3);
    lab.until_status("waiting  1");
    // Cool again: it starts beside the other one.
    lab.heat(50);
    lab.until_status("running  2");
    lab.touch("go2");
    lab.touch("go3");
    ok(&mut b);
    ok(&mut c);
}

#[test]
fn a_waiting_build_says_how_hot_the_drive_is() {
    let lab = Lab::new("heat-says");
    lab.heat(78);
    let _a = lab.sh("exec sleep 600");
    lab.until_status("running  1");
    let err = lab.dir.join("err");
    let mut b = lab.cmd(&["sh", "-c", "exit 0"]).stderr(fs::File::create(&err).unwrap()).spawn().unwrap();
    let want = "buildq: waiting: disk 78 C, brake ON: a new build waits until it is below 68 C";
    until("the reason", || lab.read("err").contains(want));
    lab.heat(40);
    assert!(end_of(&mut b).success());
}

#[test]
fn without_a_sensor_or_with_off_no_drive_is_too_hot() {
    let lab = Lab::new("heat-none");
    assert!(lab.status().contains("so there is no brake for it") || lab.status().contains("not measured on this"));
    lab.heat(90);
    let lab = lab.set("BUILDQ_DISK_TEMP_HIGH", "off");
    assert!(lab.status().contains("disk 90 C, brake switched off"), "{}", lab.status());
    ok(&mut lab.steps("a", 12, 4));
    assert_eq!(lab.peak(None), 4);
}

#[test]
fn a_build_that_starts_under_pressure_gets_one_thread() {
    let lab = Lab::new("brake-start");
    lab.pressure("io", 60.0);
    ok(&mut lab.steps("a", 10, 1));
    assert_eq!(lab.peak(None), 1);
}

#[test]
fn a_kernel_without_pressure_files_means_no_brake() {
    let lab = Lab::new("no-psi").set("BUILDQ_PRESSURE_DIR", "/nowhere").set("BUILDQ_MAX_THREADS_PER_RUN", 2);
    assert!(lab.status().contains("pressure not measured by this kernel"), "{}", lab.status());
    // Nothing says that the machine is quiet, so the limit holds.
    ok(&mut lab.steps("a", 20, 2));
    assert_eq!(lab.peak(None), 2);
}

/// Is a process of a step of this build there?
#[cfg(unix)]
fn step_runs(lab: &Lab, _: &str) -> bool {
    lab.step_pids().into_iter().any(alive)
}

/// Windows gives the number of a dead process to a new one at once, often to one of
/// another test. So look at the command lines.
#[cfg(windows)]
fn step_runs(_: &Lab, name: &str) -> bool {
    system::list().contains(&format!(" step {name} "))
}

#[test]
fn threads_come_back_after_kill_9() {
    let lab = Lab::new("kill9");
    for n in 0.. {
        fs::write(lab.dir.join("log"), "").unwrap();
        let name = format!("victim{n}");
        let mut a = lab.steps(&name, 100_000, 4);
        until("it uses all threads", || lab.peak(None) == 4);
        until("a step is seen", || step_runs(&lab, &name));
        let all = chain(a.0.id());
        let Some((victim, pid)) = all.get(n) else { break };
        kill_hard(*pid);
        assert!(was_killed_hard(end_of(&mut a.0)), "{victim}");
        lab.until_status("threads  0 of 4");
        lab.until_status("running  0");
        until("no step is left", || !step_runs(&lab, &name));
        let next = format!("after-{victim}");
        ok(&mut lab.steps(&next, 8, 4));
        assert_eq!(lab.peak(Some(&next)), 4);
    }
}

#[test]
fn buildq_itself_sleeps_while_nothing_changes() {
    let lab = Lab::new("sleep").set("BUILDQ_MAX_RUNS", 1);
    let run = lab.sh("exec sleep 600");
    lab.until_status("running  1");
    let wait = lab.sh("true");
    lab.until_status("waiting  1");
    let ticks = |k: &Kill| ticks(keeper(k.0.id()));
    let before = [ticks(&run), ticks(&wait)];
    std::thread::sleep(Duration::from_secs(2));
    // A busy loop would use up to 200 ticks (one tick is 10 ms).
    assert!(ticks(&run) - before[0] < 10 && ticks(&wait) - before[1] < 10);
}

// ---- the queue -----------------------------------------------------------------

#[test]
fn first_come_first_served_but_first_goes_first() {
    let lab = Lab::new("order").set("BUILDQ_MAX_RUNS", 1);
    let mut all = vec![lab.sh("until [ -e $DIR/go ]; do sleep 0.02; done")];
    lab.until_status("running  1");
    for (i, args) in [vec![], vec![], vec!["--first"], vec!["--first"]].iter().enumerate() {
        let text = format!("echo {i} >>$DIR/order");
        all.push(lab.start(&[args.as_slice(), &["sh", "-c", &text]].concat()));
        lab.until_status(&format!("waiting  {}", i + 1));
    }
    lab.touch("go");
    all.iter_mut().for_each(ok);
    assert_eq!(lab.read("order"), "2\n3\n0\n1\n");
}

#[test]
fn a_build_that_waited_long_enough_counts_as_first() {
    // A bit more than one second.
    let lab = Lab::new("first-after").set("BUILDQ_MAX_RUNS", 1).set("BUILDQ_FIRST_AFTER", 0.02);
    let mut all = vec![lab.sh("until [ -e $DIR/go ]; do sleep 0.02; done")];
    lab.until_status("running  1");
    let add = |i: usize, first: &[&str], after: &str| {
        let text = format!("echo {i} >>$DIR/order");
        let mut c = lab.cmd(&[first, &["sh", "-c", &text]].concat());
        let build = Kill(c.env("BUILDQ_FIRST_AFTER", after).spawn().unwrap());
        lab.until_status(&format!("waiting  {}", i + 1));
        build
    };
    all.push(add(0, &[], "0.02"));
    all.push(add(1, &[], "off"));
    all.push(add(2, &["--first"], "off"));
    until("two that count as first", || lab.status().matches(" first ").count() == 2);
    lab.touch("go");
    all.iter_mut().for_each(ok);
    // Without the time in line it would be 2, 0, 1.
    assert_eq!(lab.read("order"), "0\n2\n1\n");
}

#[test]
fn one_run_at_a_time_for_each_key() {
    let lab = Lab::new("key");
    let hold = "touch $DIR/a-up; until [ -e $DIR/go ]; do sleep 0.02; done; touch $DIR/a-end";
    let mut a = lab.start(&["--key", "k", "sh", "-c", hold]);
    until("a runs", || lab.has("a-up"));
    let mut b = lab.start(&["--key", "k", "sh", "-c", "test -e $DIR/a-end"]);
    lab.until_status("waiting  1");
    // Another key and no key pass the one that waits.
    assert!(lab.run(&["--key", "other", "true"]).status.success());
    assert!(lab.run(&["true"]).status.success());
    assert!(lab.status().contains("waiting  1"));
    lab.touch("go");
    ok(&mut a);
    ok(&mut b);
}

#[test]
fn a_new_build_waits_for_memory_and_says_so() {
    let lab = Lab::new("memory");
    let file = lab.dir.join("meminfo");
    fs::write(&file, "MemTotal: 9000000 kB\nMemAvailable: 1048576 kB\n").unwrap();
    let lab = lab.set("BUILDQ_MEMINFO", file.display()).set("BUILDQ_MIN_FREE_MEMORY", "2G");
    let err = fs::File::create(lab.dir.join("err")).unwrap();
    let mut a = Kill(lab.cmd(&["touch", &format!("{}/ran", lab.dir.display())]).stderr(err).spawn().unwrap());
    until("the reason", || lab.read("err").contains("1.0 GiB of memory available, 2.0 GiB needed"));
    assert!(!lab.has("ran"));
    fs::write(&file, "MemAvailable: 4194304 kB\n").unwrap();
    ok(&mut a);
    assert!(lab.has("ran"));
}

#[test]
fn while_the_load_is_high_one_build_runs_and_the_next_one_waits() {
    let lab = Lab::new("load").set("BUILDQ_MAX_LOAD", 8);
    lab.load(30.0);
    let wait = |n: u32| lab.sh(&format!("until [ -e $DIR/go{n} ]; do sleep 0.02; done"));
    // Alone it starts: the load may come from something that never ends.
    let mut a = wait(1);
    lab.until_status("running  1");
    let err = lab.dir.join("err");
    let mut b = lab.cmd(&["sh", "-c", "until [ -e $DIR/go2 ]; do sleep 0.02; done"]);
    let mut b = Kill(b.stderr(fs::File::create(&err).unwrap()).spawn().unwrap());
    let want = "buildq: waiting: load 30.0: a new build waits until it is not above 8";
    until("the reason", || lab.read("err").contains(want));
    std::thread::sleep(Duration::from_secs(1));
    let status = lab.status();
    assert!(status.contains("running  1") && status.contains("waiting  1"), "{status}");
    assert!(status.contains("load     30.0, TOO HIGH, no second build starts; a new build waits above 8"), "{status}");
    // The first one ends, and the next one is then alone.
    lab.touch("go1");
    ok(&mut a);
    lab.until_status("waiting  0");
    let mut c = wait(3);
    lab.until_status("waiting  1");
    // At the limit is not above it.
    lab.load(8.0);
    lab.until_status("running  2");
    lab.touch("go2");
    lab.touch("go3");
    ok(&mut b);
    ok(&mut c);
}

#[test]
fn a_load_that_is_off_or_unknown_stops_nothing() {
    let start_two = |lab: &Lab| {
        let mut both = [1, 2].map(|_| lab.sh("until [ -e $DIR/go ]; do sleep 0.02; done"));
        lab.until_status("running  2");
        lab.touch("go");
        both.iter_mut().for_each(ok);
    };
    let lab = Lab::new("load-off").set("BUILDQ_MAX_LOAD", "off");
    lab.load(500.0);
    assert!(lab.status().contains("load     500.0, no limit"), "{}", lab.status());
    start_two(&lab);
    let lab = Lab::new("load-none").set("BUILDQ_MAX_LOAD", 1);
    fs::write(lab.dir.join("load"), "nan x\n").unwrap();
    assert!(lab.status().contains("load     not measured"), "{}", lab.status());
    start_two(&lab);
}

/// Counters of 8 processors that go on until this is dropped, as in /proc/stat.
struct Processors {
    idle: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

const END: u64 = u64::MAX;

impl Processors {
    fn new(lab: &Lab, idle: u64) -> Processors {
        let file = lab.dir.join("stat");
        let write = move |busy: u64, idle: u64| {
            let new = file.with_extension("new");
            fs::write(&new, format!("cpu  {busy} 0 0 {idle} 0 0 0 0 0 0\n{}intr 1\n", "cpu0 1 1\n".repeat(8))).unwrap();
            fs::rename(&new, &file).unwrap();
        };
        let (mut busy, mut free) = (1000, 1000);
        write(busy, free);
        let idle = Arc::new(AtomicU64::new(idle));
        let now = idle.clone();
        let thread = std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(20));
            match now.load(Ordering::Relaxed) {
                END => break,
                n => (busy, free) = (busy + 8 - n, free + n),
            }
            write(busy, free);
        });
        Processors { idle, thread: Some(thread) }
    }

    fn set(&self, idle: u64) {
        self.idle.store(idle, Ordering::Relaxed);
    }
}

impl Drop for Processors {
    fn drop(&mut self) {
        self.set(END);
        let _ = self.thread.take().map(JoinHandle::join);
    }
}

#[test]
fn a_second_build_waits_until_enough_processors_are_free() {
    let lab = Lab::new("few-processors").set("BUILDQ_MIN_FREE_PROCESSORS", 2);
    let processors = Processors::new(&lab, 1);
    let wait = |n: u32| lab.sh(&format!("until [ -e $DIR/go{n} ]; do sleep 0.02; done"));
    // Alone it starts at once: what keeps them busy may never end.
    let mut a = wait(1);
    lab.until_status("running  1");
    let err = lab.dir.join("err");
    let mut b = lab.cmd(&["sh", "-c", "until [ -e $DIR/go2 ]; do sleep 0.02; done"]);
    let mut b = Kill(b.stderr(fs::File::create(&err).unwrap()).spawn().unwrap());
    // The first one is young: its needs do not show yet, so they count too.
    until("the reason", || {
        lab.read("err").contains("buildq: waiting: 1.0 processors are free: a new build waits until")
    });
    let status = lab.status();
    assert!(status.contains("running  1") && status.contains("waiting  1"), "{status}");
    let want = "idle     1.0 processors, TOO FEW, no second build starts; a new build beside others needs 2";
    assert!(status.contains(want), "{status}");
    processors.set(8);
    lab.until_status("running  2");
    lab.touch("go1");
    lab.touch("go2");
    ok(&mut a);
    ok(&mut b);
}

#[test]
fn builds_that_come_together_do_not_all_start_together() {
    // Enough for one more, and not for two: the numbers never show the new ones.
    let lab = Lab::new("idle-herd").set("BUILDQ_MIN_FREE_PROCESSORS", 3);
    let _processors = Processors::new(&lab, 7);
    let mut all: Vec<_> = (0..4).map(|_| lab.sh("until [ -e $DIR/go ]; do sleep 0.02; done")).collect();
    lab.until_status("running  2");
    std::thread::sleep(Duration::from_secs(2));
    assert!(lab.status().contains("running  2"), "{}", lab.status());
    lab.touch("go");
    all.iter_mut().for_each(ok);
}

#[test]
fn free_processors_that_are_off_or_unknown_stop_nothing() {
    let start_two = |lab: &Lab| {
        let mut both = [1, 2].map(|_| lab.sh("until [ -e $DIR/go ]; do sleep 0.02; done"));
        lab.until_status("running  2");
        lab.touch("go");
        both.iter_mut().for_each(ok);
    };
    let lab = Lab::new("idle-off").set("BUILDQ_MIN_FREE_PROCESSORS", "off");
    let processors = Processors::new(&lab, 0);
    assert!(lab.status().contains("idle     0.0 processors, no limit"), "{}", lab.status());
    start_two(&lab);
    drop(processors);
    let lab = Lab::new("idle-none").set("BUILDQ_MIN_FREE_PROCESSORS", 8);
    fs::write(lab.dir.join("stat"), "cpu  1 2 x\n").unwrap();
    assert!(lab.status().contains("idle     not measured"), "{}", lab.status());
    start_two(&lab);
}

/// Windows has no Ctrl-Z that stops a program.
#[cfg(unix)]
#[test]
fn a_frozen_waiter_does_not_hold_up_the_queue() {
    let lab = Lab::new("frozen").set("BUILDQ_MAX_RUNS", 1);
    let mut a = lab.sh("until [ -e $DIR/go ]; do sleep 0.02; done");
    lab.until_status("running  1");
    // Its own process group: Linux drops a SIGTSTP for a group without a parent
    // in its session, and that is what the tests are on a machine without a terminal.
    let mut b = Kill(lab.cmd(&["sh", "-c", "true"]).process_group(0).spawn().unwrap());
    lab.until_status("waiting  1");
    let keeper = child_of(b.0.id());
    // Its few moments with the internal lock are possible here, so let it wait.
    std::thread::sleep(Duration::from_millis(50));
    signal(keeper, libc::SIGTSTP);
    lab.until_status("stopped");
    lab.touch("go");
    ok(&mut a);
    ok(&mut lab.sh("true"));
    signal(keeper, libc::SIGCONT);
    ok(&mut b);
}

// ---- being invisible -----------------------------------------------------------

/// The sh of a Windows machine changes some arguments itself; see the next test.
#[cfg(unix)]
#[test]
fn exit_code_streams_and_arguments_pass_through() {
    for scope in ["on", "off"] {
        let lab = Lab::new(&format!("pass-{scope}")).set("BUILDQ_SCOPE", scope);
        let odd = "a $HOME ${X} %n \"q\" 'r' \\ é\n*";
        let mut c = lab.cmd(&["sh", "-c", "cat; printf %s \"$1\"; echo err >&2; exit 42", "sh", odd]);
        let mut k = c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        k.stdin.take().unwrap().write_all(b"in ").unwrap();
        let out = output_of(k);
        assert_eq!(out.status.code(), Some(42));
        assert_eq!(String::from_utf8(out.stdout).unwrap(), format!("in {odd}"));
        assert!(String::from_utf8(out.stderr).unwrap().ends_with("err\n"));
        assert_eq!(lab.run(&["/no/such/program"]).status.code(), Some(127));
        assert_eq!(lab.run(&["/"]).status.code(), Some(126));
        assert_eq!(lab.run(&["sh", "-c", "kill -SEGV $$"]).status.signal(), Some(libc::SIGSEGV));
        let log = lab.read("runs.log");
        assert_eq!(log.lines().count(), 4, "{log}");
        assert!(log.contains("exit=42") && log.contains("exit=139"), "{log}");
    }
}

#[cfg(windows)]
#[test]
fn exit_code_streams_and_arguments_pass_through_on_windows() {
    let lab = Lab::new("pass");
    let me = stand_in().display().to_string();
    let odd = "a %PATH% ^x & \"q\" 'r' c:\\d\\ é * \\\"";
    let mut k = lab
        .cmd(&[&me, "pass", odd, ""])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    k.stdin.take().unwrap().write_all(b"in ").unwrap();
    let out = output_of(k);
    assert_eq!(out.status.code(), Some(42));
    assert_eq!(String::from_utf8(out.stdout).unwrap(), format!("in {odd}||"));
    assert!(String::from_utf8(out.stderr).unwrap().ends_with("err\n"));
    assert_eq!(lab.run(&["no-such-program"]).status.code(), Some(127));
    // An access violation, as a program that crashed has it.
    assert_eq!(lab.run(&[&me, "exit", "-1073741819"]).status.code(), Some(-1073741819));
    assert_eq!(lab.read("runs.log").lines().count(), 3);

    // Tools such as npm are .cmd files, and people leave the ending out.
    let tools = lab.dir.join("my tools");
    fs::create_dir(&tools).unwrap();
    fs::write(tools.join("tool.cmd"), "@echo off\r\necho got %1 %2\r\nexit /b 7\r\n").unwrap();
    let old = std::env::var("PATH").unwrap();
    let lab = lab.set("PATH", format!("{};{old}", tools.display()));
    let out = lab.run(&["tool", "x", "a b"]);
    assert_eq!((out.status.code(), &*String::from_utf8_lossy(&out.stdout)), (Some(7), "got x \"a b\"\r\n"));
}

/// Windows refuses the memory, and the program sees that. Nothing ends it.
#[cfg(windows)]
#[test]
fn a_build_cannot_take_too_much_memory() {
    let me = stand_in().display().to_string();
    for (limit, fits) in [("off", true), ("300M", false)] {
        let lab = Lab::new("too-much").set("BUILDQ_MEMORY_MAX", limit);
        let out = lab.run(&[&me, "eat", "600"]);
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.success(), fits, "{err}");
        assert_eq!(err.contains("(setting memory_max)"), !fits, "{err}");
        lab.until_status("threads  0 of 4");
    }
}

/// Only where systemd gives the user the memory limit; elsewhere buildq says so.
#[cfg(target_os = "linux")]
#[test]
fn a_build_that_takes_too_much_memory_is_ended() {
    let lab = Lab::new("too-much")
        .set("BUILDQ_MEMORY_HIGH", "off")
        .set("BUILDQ_MEMORY_MAX", "50M")
        .set("BUILDQ_SWAP_MAX", "0");
    // tail keeps a line without an end in memory.
    let out = lab.run(&["sh", "-c", "head -c 300M /dev/zero | tail | wc -c"]);
    if !String::from_utf8_lossy(&out.stderr).contains("for this build") {
        assert_ne!(String::from_utf8_lossy(&out.stdout).trim(), "314572800");
    }
    lab.until_status("threads  0 of 4");
}

/// macOS has no systemd and no scopes; see the next test.
#[cfg(target_os = "linux")]
#[test]
fn without_systemd_it_says_one_line_and_runs() {
    let lab = Lab::new("nosystemd").set("XDG_RUNTIME_DIR", "/nowhere").set("DBUS_SESSION_BUS_ADDRESS", "x");
    let out = lab.run(&["echo", "hi"]);
    assert_eq!(out.stdout, b"hi\n");
    let err = String::from_utf8(out.stderr).unwrap();
    assert_eq!(err.lines().count(), 1, "{err}");
    assert!(err.contains("no processor weight and memory limit"), "{err}");
}

/// Linux measures the pressure on the disk and has scopes.
#[cfg(not(target_os = "linux"))]
#[test]
fn a_setting_that_does_nothing_here_says_so() {
    let lab = Lab::new("no-effect").set("BUILDQ_MEMORY_HIGH", "50M");
    let out = lab.run(&["echo", "hi"]);
    assert_eq!(out.stdout, b"hi\n");
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.lines().count() == 1 && err.contains("memory_high does nothing here"), "{err}");
    let out = String::from_utf8(lab.run(&["set", "disk_pressure_high", "30"]).stdout).unwrap();
    assert!(out.contains("does nothing here"), "{out}");
    let out = String::from_utf8(lab.run(&["set"]).stdout).unwrap();
    assert!(out.contains("measure disk pressure"), "{out}");
    // With the numbers of the system: a level for the memory, nothing for the disk.
    let out = lab.cmd(&["--status"]).env_remove("BUILDQ_PRESSURE_DIR").output().unwrap();
    let out = String::from_utf8(out.stdout).unwrap();
    assert!(out.contains("disk not measured on this system, memory "), "{out}");
    assert!(out.contains("on while the memory level is critical") && !out.contains('%'), "{out}");
}

/// Its version is 3.81, which knows no `--jobserver-auth`.
#[cfg(target_os = "macos")]
#[test]
fn the_make_of_macos_runs_but_does_not_share_the_pool() {
    for (makeflags, peak) in [("off", 1), ("on", 4)] {
        let lab = Lab::new(&format!("make-{makeflags}")).set("BUILDQ_MAKEFLAGS", makeflags);
        let rule = "\t@echo + m $$$$ >>$(DIR)/log; sleep 1; echo - m $$$$ >>$(DIR)/log\n";
        fs::write(lab.dir.join("Makefile"), format!("all: a b c d e f\na b c d e f:\n{rule}")).unwrap();
        let out = lab.run(&["/usr/bin/make", "-C", &lab.dir.display().to_string()]);
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!((out.status.code(), &*err, lab.peak(None)), (Some(0), "", peak), "makeflags = {makeflags}");
    }
}

/// For Windows see `ctrl_break_ends_the_build`.
#[cfg(unix)]
#[test]
fn signals_reach_the_command_and_leave_nothing_behind() {
    let lab = Lab::new("signals");
    // The command answers the signal itself; its helper process does not.
    let text = "trap 'exit 5' TERM; sleep 600 & echo $! >$DIR/pid; touch $DIR/up; wait";
    let mut a = lab.sh(text);
    until("it runs", || lab.has("up"));
    let helper: i32 = lab.read("pid").trim().parse().unwrap();
    assert!(alive(helper));
    signal(a.0.id(), libc::SIGTERM);
    assert_eq!(end_of(&mut a.0).code(), Some(5));
    assert!(!alive(helper));

    // One that still waits ends at once.
    let lab = Lab::new("signals-wait").set("BUILDQ_MAX_RUNS", 1);
    let _a = lab.sh("exec sleep 600");
    lab.until_status("running  1");
    let mut b = lab.sh("touch $DIR/ran");
    lab.until_status("waiting  1");
    signal(b.0.id(), libc::SIGINT);
    assert_eq!(end_of(&mut b.0).signal(), Some(libc::SIGINT));
    lab.until_status("waiting  0");
    assert!(!lab.has("ran"));
}

/// For Windows see `ctrl_break_ends_the_build`.
#[cfg(unix)]
#[test]
fn ctrl_c_on_a_terminal() {
    let lab = Lab::new("ctrl-c");
    let (mut a, mut b) = (0, 0);
    let null = std::ptr::null_mut();
    assert_eq!(unsafe { libc::openpty(&mut a, &mut b, null, null.cast(), null.cast()) }, 0);
    let (mut term, side) = unsafe { (fs::File::from_raw_fd(a), fs::File::from_raw_fd(b)) };
    // Not a trap of the shell: bash 3.2 of macOS does not count each Ctrl-C.
    let mut c = lab.cmd(&[&system::stand_in().display().to_string(), "ints", "13", "3"]);
    c.stdin(side.try_clone().unwrap()).stdout(side.try_clone().unwrap()).stderr(side);
    unsafe {
        c.pre_exec(|| {
            libc::setsid();
            libc::ioctl(0, libc::TIOCSCTTY as _, 0);
            Ok(())
        });
    }
    let mut k = Kill(c.spawn().unwrap());
    drop(c);
    // Somebody must read the screen: macOS lets the program end only then.
    let mut screen = term.try_clone().unwrap();
    std::thread::spawn(move || while matches!(screen.read(&mut [0; 4096]), Ok(n) if n > 0) {});
    term.write_all(b"hello\n").unwrap();
    until("the command read from the terminal", || lab.has("up"));
    term.write_all(b"\x03").unwrap();
    until("the command saw Ctrl-C", || !lab.read("ints").is_empty());
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(lab.read("ints"), "x\n", "one Ctrl-C arrives once");
    for n in 2..=12 {
        term.write_all(b"\x03").unwrap();
        until("the next one", || lab.read("ints").lines().count() >= n);
        std::thread::sleep(Duration::from_millis(100));
    }
    // Longer than buildq needs to find out who sent it.
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(lab.read("ints").lines().count(), 12, "each Ctrl-C arrives once");
    assert!(k.0.try_wait().unwrap().is_none());
    // The terminal did not send this one, so only buildq can pass it on.
    signal(k.0.id(), libc::SIGINT);
    assert_eq!(end_of(&mut k.0).code(), Some(3));
}

/// Also while buildq forks, waits in line or starts the command.
#[cfg(unix)]
#[test]
fn a_signal_is_never_lost() {
    let lab = Lab::new("any-moment");
    let mut lost = Vec::new();
    for sig in [libc::SIGTERM, libc::SIGINT] {
        for n in 0..60u64 {
            let mut c = lab.cmd(&["sleep", "600"]).stderr(Stdio::null()).spawn().unwrap();
            std::thread::sleep(Duration::from_micros(n * 700));
            signal(c.id(), sig);
            let begin = Instant::now();
            while c.try_wait().unwrap().is_none() {
                if begin.elapsed() > Duration::from_secs(5) {
                    lost.push((sig, n));
                    signal(c.id(), libc::SIGKILL);
                    c.wait().unwrap();
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
    assert_eq!(lost, [], "signal and round");
}

/// Windows has no signals, but a console that tells all its programs. Ctrl-Break
/// takes the same way as Ctrl-C, and a test can send it to one group only.
#[cfg(windows)]
#[test]
fn ctrl_break_ends_the_build() {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::Foundation::STATUS_CONTROL_C_EXIT;
    use windows_sys::Win32::System::Console::{GenerateConsoleCtrlEvent, CTRL_BREAK_EVENT};
    use windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;
    let me = stand_in().display().to_string();
    let start = |lab: &Lab, args: &[&str]| {
        let mut c = lab.cmd(&[&[&*me], args].concat());
        Kill(c.creation_flags(CREATE_NEW_PROCESS_GROUP).stderr(Stdio::null()).spawn().unwrap())
    };
    let tell = |k: &Kill| assert_ne!(unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, k.0.id()) }, 0);

    // The command answers with its own code; its helper takes no notice.
    let lab = Lab::new("break");
    let mut a = start(&lab, &["answers", "5"]);
    until("both run", || lab.has("up") && lab.has("pid"));
    let helper: i32 = lab.read("pid").trim().parse().unwrap();
    assert!(alive(helper));
    tell(&a);
    assert_eq!(end_of(&mut a.0).code(), Some(5));
    assert!(!alive(helper));

    // One that still waits ends at once.
    let lab = Lab::new("break-wait").set("BUILDQ_MAX_RUNS", 1);
    let _a = lab.start(&[&me, "sleep"]);
    lab.until_status("running  1");
    let mut b = start(&lab, &["touch"]);
    lab.until_status("waiting  1");
    tell(&b);
    assert_eq!(end_of(&mut b.0).code(), Some(STATUS_CONTROL_C_EXIT));
    lab.until_status("waiting  0");
    assert!(!lab.has("up"));

    // At any moment of a start.
    let lab = Lab::new("break-any");
    let mut lost = Vec::new();
    for n in 0..40 {
        let mut c = start(&lab, &["sleep"]);
        std::thread::sleep(Duration::from_millis(n * 2));
        tell(&c);
        let begin = Instant::now();
        while c.0.try_wait().unwrap().is_none() {
            // Once: Windows refuses to end a program that ends already.
            if begin.elapsed() > Duration::from_secs(8) && lost.last() != Some(&n) {
                lost.push(n);
                kill_hard(c.0.id());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    assert_eq!(lost, [], "rounds of 2 ms");
    lab.until_status("running  0");
}

/// What `kill -9` does to a unix build, seen from inside: nothing runs on.
#[cfg(windows)]
#[test]
fn a_server_may_stay_when_the_build_ends_but_not_when_buildq_is_killed() {
    let me = stand_in().display().to_string();
    for killed in [false, true] {
        let lab = Lab::new("server");
        let mut a = lab.start(&[&me, "starts-server", if killed { "stay" } else { "end" }]);
        until("the server runs", || lab.read("pid").ends_with('\n'));
        let server: i32 = lab.read("pid").trim().parse().unwrap();
        if killed {
            kill_hard(a.0.id());
            end_of(&mut a.0);
            until("nothing is left", || !alive(server));
        } else {
            ok(&mut a);
            // It holds no lock, and its life does not hang on ours.
            std::thread::sleep(Duration::from_millis(300));
            assert!(alive(server), "a server may stay");
            let status = lab.status();
            kill_hard(server as u32);
            assert!(status.contains("threads  0 of 4") && status.contains("running  0"), "{status}");
        }
    }
}

/// For Windows see the test before this one.
#[cfg(unix)]
#[test]
fn a_server_that_the_command_starts_holds_no_lock() {
    let lab = Lab::new("server");
    let text = format!("{} >/dev/null 2>&1 & echo $! >$DIR/pid; sleep 0.2", server());
    ok(&mut lab.sh(&text));
    let server: i32 = lab.read("pid").trim().parse().unwrap();
    assert!(alive(server), "a server may stay");
    let open = open_files(server, &lab.dir.join("state"));
    let status = lab.status();
    signal(server as u32, libc::SIGKILL);
    assert_eq!(open, Vec::<PathBuf>::new());
    assert!(status.contains("threads  0 of 4") && status.contains("running  0"), "{status}");
}

#[test]
fn buildq_inside_buildq_uses_the_place_that_it_has() {
    let lab = Lab::new("nested").set("BUILDQ_MAX_RUNS", 1);
    let me = env!("CARGO_BIN_EXE_buildq");
    assert_eq!(lab.run(&["--key", "k", me, "--key", "k", "sh", "-c", "exit 9"]).status.code(), Some(9));
    // A left-over variable of a build that has ended means nothing.
    let lab = lab.set("BUILDQ_RUN", "0:0");
    assert!(lab.run(&["true"]).status.success());
    assert_eq!(lab.read("runs.log").lines().count(), 2);
}

// ---- settings change while builds run ------------------------------------------

/// Replace the file at once, as an editor or `buildq set` does.
fn config(lab: &Lab, text: &str) {
    let new = lab.dir.join("config.tmp");
    fs::write(&new, format!("max_runs = 4\nmin_free_memory = off\n{text}")).unwrap();
    fs::rename(new, lab.dir.join("config")).unwrap();
}

/// Wait until every build knows the new size, and the pool is at `want`.
fn settled(lab: &Lab, want: &str) {
    until(&format!("`{want}` with the new settings"), || {
        let s = lab.status();
        s.contains(want) && !s.contains("another pool size")
    });
}

fn endless(lab: &Lab, name: &str, peak: &str) -> Kill {
    // It sleeps in read(), as cargo does.
    lab.build(&[name, "100000", peak, "600"])
}

fn more_steps(lab: &Lab, name: &str, n: usize) {
    let count = || lab.read("log").matches(&format!("+ {name} ")).count();
    let begun = count();
    until("more steps", || count() >= begun + n);
}

#[test]
fn the_pool_gets_smaller_and_larger_under_two_builds() {
    let lab = Lab::new("resize");
    let a = endless(&lab, "a", "4");
    until("a uses all", || lab.peak(None) == 4);
    let b = endless(&lab, "b", "2");
    until("b has its share", || lab.peak(Some("b")) >= 2);
    for _ in 0..2 {
        config(&lab, "threads = 2\nmax_threads_per_run = 2\n");
        settled(&lab, "threads  2 of 2");
        lab.comes_down_to(2);
        // Both go on, each with its one thread.
        let peak = lab.peak_from_here(|| {
            more_steps(&lab, "a", 8);
            more_steps(&lab, "b", 8);
        });
        assert_eq!(peak, 2);
        config(&lab, "threads = 4\nmax_threads_per_run = 4\n");
        lab.until_status("threads  4 of 4");
    }
    assert_eq!(lab.peak(None), 4, "never more than the larger pool");
    drop((a, b));
    lab.until_status("threads  0 of 4");
    // No thread is lost.
    ok(&mut lab.steps("c", 8, 4));
    assert_eq!(lab.peak(Some("c")), 4);
}

#[test]
fn a_pool_smaller_than_the_number_of_builds_leaves_each_its_thread() {
    // One thread also means one build at a time. With a scope the second one would stand still.
    let lab = Lab::new("resize-one").set("BUILDQ_SCOPE", "off");
    let (a, b) = (endless(&lab, "a", "1"), endless(&lab, "b", "1"));
    lab.until_status("running  2");
    until("the pool is full", || lab.status().contains("threads  4 of 4"));
    config(&lab, "threads = 1\n");
    settled(&lab, "threads  2 of 1");
    lab.comes_down_to(2);
    assert_eq!(
        lab.peak_from_here(|| {
            more_steps(&lab, "a", 8);
            more_steps(&lab, "b", 8);
        }),
        2
    );
    // A new build gets nothing before there is room below the new size.
    let mut c = lab.sh("touch $DIR/ran");
    lab.until_status("waiting  1");
    drop(a);
    lab.until_status("threads  1 of 1");
    more_steps(&lab, "b", 5);
    assert!(!lab.has("ran"));
    drop(b);
    ok(&mut c);
    assert!(lab.has("ran"));
}

#[test]
fn a_faulty_file_changes_nothing_for_a_running_build() {
    let lab = Lab::new("faulty");
    let _a = endless(&lab, "a", "4");
    until("a uses all", || lab.peak(None) == 4);
    // `set` below must also work on a machine with two processors.
    config(&lab, "max_runs = 2\nthreads = many\n");
    lab.until_status("keeps old settings");
    let status = lab.status();
    assert!(status.contains("MISTAKE  in the config file") && status.contains("`many`"), "{status}");
    more_steps(&lab, "a", 10);
    // It still uses all of them. On a busy machine not in each ten steps.
    until("four at once", || lab.peak_from_here(|| more_steps(&lab, "a", 10)) == 4);
    assert_eq!(lab.peak(None), 4);
    // `set` does not build on a file that nobody can read.
    let out = lab.run(&["set", "max_runs", "1"]);
    assert_eq!(out.status.code(), Some(125));
    // It can repair the line.
    assert!(lab.run(&["set", "threads", "2"]).status.success());
    until("all is well", || !lab.status().contains("MISTAKE") && !lab.status().contains("old settings"));
}

#[test]
fn a_variable_wins_over_a_new_file() {
    let lab = Lab::new("variable").set("BUILDQ_THREADS", 2);
    let _a = endless(&lab, "a", "2");
    until("a uses its pool", || lab.peak(None) == 2);
    let out = lab.run(&["set", "threads", "4"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("BUILDQ_THREADS is set here, and that wins"));
    let list = String::from_utf8(lab.run(&["set"]).stdout).unwrap();
    assert!(list.contains("fixed by BUILDQ_THREADS"), "{list}");
    // max_threads_per_run has no variable: when it counts, the file was read.
    config(&lab, "threads = 4\nmax_threads_per_run = 1\npressure_high = off\n");
    lab.until_status("threads  1 of 2");
    config(&lab, "threads = 4\nmax_threads_per_run = 4\npressure_high = off\n");
    lab.until_status("threads  2 of 2");
    more_steps(&lab, "a", 20);
    assert_eq!(lab.peak(None), 2);
}

#[test]
fn a_pause_holds_new_builds_only() {
    let lab = Lab::new("pause");
    let _a = endless(&lab, "a", "2");
    until("a runs", || lab.peak(None) >= 2);
    assert!(lab.run(&["set", "paused", "on"]).status.success());
    assert!(lab.status().contains("PAUSED"));
    let err = fs::File::create(lab.dir.join("err")).unwrap();
    let mut b =
        Kill(lab.cmd(&["--first", "touch", &format!("{}/ran", lab.dir.display())]).stderr(err).spawn().unwrap());
    until("the reason", || lab.read("err").contains("buildq is paused"));
    more_steps(&lab, "a", 10);
    assert!(!lab.has("ran"));
    assert!(lab.run(&["set", "paused", "off"]).status.success());
    ok(&mut b);
    assert!(lab.has("ran"));
}

#[test]
fn a_waiting_build_takes_the_new_limit_of_builds() {
    let lab = Lab::new("live-runs");
    config(&lab, "threads = 4\nmax_runs = 1\n");
    let _a = lab.sh("exec sleep 600");
    lab.until_status("running  1");
    let mut b = lab.sh("true");
    lab.until_status("waiting  1");
    assert!(lab.run(&["set", "max_runs", "2"]).status.success());
    ok(&mut b);
}

/// Only with a scope, and a machine without systemd has none.
#[cfg(target_os = "linux")]
#[test]
fn a_build_above_a_smaller_limit_stands_still_until_its_turn() {
    let lab = Lab::new("above").set("BUILDQ_SCOPE", "on");
    config(&lab, "threads = 4\nmax_runs = 2\n");
    let mut a = lab.sh("until [ -e $DIR/go ]; do sleep 0.02; done");
    lab.until_status("running  1");
    let err = fs::File::create(lab.dir.join("err")).unwrap();
    let count = "while [ ! -e $DIR/end ]; do echo x >>$DIR/count; sleep 0.02; done";
    let mut b = Kill(lab.cmd(&["sh", "-c", count]).stderr(err).spawn().unwrap());
    lab.until_status("running  2");
    until("b works", || lab.has("count"));
    let scope = fs::read_to_string(format!("/proc/{}/cgroup", child_of(child_of(b.0.id())))).unwrap();
    if !scope.trim_end().ends_with(".scope") {
        return;
    }
    assert!(lab.run(&["set", "max_runs", "1"]).status.success());
    lab.until_status("frozen");
    let lines = lab.read("count").len();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(lab.read("count").len(), lines, "it still works");
    // A new build does not go before the one that stands still.
    let mut c = lab.sh("true");
    lab.until_status("waiting  1");
    lab.touch("go");
    ok(&mut a);
    until("b goes on", || lab.read("count").len() > lines);
    assert!(lab.read("err").contains("stands still until its turn"), "{}", lab.read("err"));
    lab.touch("end");
    ok(&mut b);
    ok(&mut c);
}

/// A signal must reach a build that stands still.
#[cfg(target_os = "linux")]
#[test]
fn a_frozen_build_can_be_ended() {
    let lab = Lab::new("above-end").set("BUILDQ_SCOPE", "on");
    config(&lab, "threads = 4\nmax_runs = 2\n");
    let _a = lab.sh("exec sleep 600");
    lab.until_status("running  1");
    let mut b = lab.sh("touch $DIR/works; exec sleep 600");
    until("b works", || lab.has("works"));
    let command = child_of(child_of(b.0.id())) as i32;
    if !fs::read_to_string(format!("/proc/{command}/cgroup")).unwrap().trim_end().ends_with(".scope") {
        return;
    }
    assert!(lab.run(&["set", "max_runs", "1"]).status.success());
    lab.until_status("frozen");
    signal(b.0.id(), libc::SIGTERM);
    assert!(!end_of(&mut b.0).success());
    until("it is gone", || !alive(command));
}

/// A stand-in for docker. Its container is a normal program in the folder of the box.
#[cfg(target_os = "linux")]
const DOCKER: &str = r#"#!/bin/bash
echo "$@" >>"$DIR/docker.log"
state=$DIR/container
set_state() { echo "$1" >"$state.new" && mv "$state.new" "$state"; }
case $1 in
inspect) exec cat "$state" ;;
pause) set_state paused ;;
unpause) set_state running ;;
rm) rm -f "$state" ;;
run)
    for a; do
        shift
        case $a in
        --volume=*:/box/src) src=${a#*=} src=${src%:*} ;;
        image) break ;;
        esac
    done
    cd "$src" || exit
    set_state running
    "$@"
    r=$?
    rm -f "$state"
    exit $r
    ;;
esac
"#;

/// A repository with one commit, and buildq in it.
#[cfg(target_os = "linux")]
fn box_lab(name: &str) -> Lab {
    let lab = Lab::new(name);
    let docker = lab.script("docker", DOCKER);
    let dir = lab.dir.join("boxes").display().to_string();
    let lab = lab.set("BUILDQ_BOX_PROGRAM", docker).set("BUILDQ_BOX_IMAGE", "image").set("BUILDQ_BOX_DIR", dir);
    fs::create_dir(lab.dir.join("repo")).unwrap();
    git(&lab, &["init", "--quiet"]);
    commit(&lab, "one");
    lab
}

#[cfg(target_os = "linux")]
fn git(lab: &Lab, args: &[&str]) {
    let who = ["-c", "user.name=t", "-c", "user.email=t", "-c", "commit.gpgsign=false"];
    let done = Command::new("git").args(who).args(args).current_dir(lab.dir.join("repo")).status().unwrap();
    assert!(done.success(), "{args:?}");
}

#[cfg(target_os = "linux")]
fn commit(lab: &Lab, text: &str) {
    fs::write(lab.dir.join("repo/file"), text).unwrap();
    git(lab, &["add", "."]);
    git(lab, &["commit", "--quiet", "-m", text]);
}

#[cfg(target_os = "linux")]
fn boxed(lab: &Lab, args: &[&str]) -> Command {
    let mut c = lab.cmd(args);
    c.current_dir(lab.dir.join("repo")).stdout(Stdio::piped()).stderr(Stdio::piped());
    c
}

#[cfg(target_os = "linux")]
#[test]
fn a_box_has_the_files_of_the_commit() {
    let lab = box_lab("box-files");
    let run = |args: &[&str]| output_of(boxed(&lab, args).spawn().unwrap());
    fs::write(lab.dir.join("repo/open"), "not committed").unwrap();
    fs::write(lab.dir.join("repo/file"), "changed").unwrap();
    let out = run(&["--box", "HEAD", "sh", "-c", "ls; cat file; touch left; exit 7"]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "file\none", "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(out.status.code(), Some(7));
    let log = lab.read("docker.log");
    for part in ["--network=none", "--cap-drop=ALL", "--user=", "--cpuset-cpus=", "--env=CARGO_MAKEFLAGS=-j4"] {
        assert!(log.contains(part), "{part}: {log}");
    }
    assert!(lab.read("runs.log").contains("box "), "{}", lab.read("runs.log"));

    // What the last build wrote is gone, and another commit has other files.
    commit(&lab, "two");
    let out = run(&["--box=HEAD", "sh", "-c", "ls; cat file"]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "file\nopen\ntwo");
    let out = run(&["--clean", "--box=HEAD~1", "cat", "file"]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "one");
}

#[cfg(target_os = "linux")]
#[test]
fn a_box_that_cannot_work_says_why() {
    let lab = box_lab("box-wrong");
    let fails = |c: &mut Command, why: &str| {
        let out = output_of(c.spawn().unwrap());
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        assert!(out.status.code() == Some(125) && err.contains(why), "{err}");
    };
    fails(&mut boxed(&lab, &["--box", "nothing", "true"]), "no commit `nothing`");
    fails(&mut boxed(&lab, &["--box", "--all", "true"]), "no commit `--all`");
    fails(boxed(&lab, &["--box", "HEAD", "true"]).env("BUILDQ_BOX_IMAGE", "off"), "box_image");
    fails(boxed(&lab, &["--box", "HEAD", "true"]).env("BUILDQ_BOX_DIR", "/a:b"), "box_dir");
    assert!(!lab.has("docker.log"));
    let inner = [env!("CARGO_BIN_EXE_buildq"), "--box", "HEAD", "true"];
    fails(&mut boxed(&lab, &inner), "inside another build");
}

#[cfg(target_os = "linux")]
#[test]
fn a_box_has_one_build_at_a_time_and_goes_with_it() {
    let lab = box_lab("box-end");
    let sleep = "touch $DIR/works; exec sleep 600";
    let mut a = Kill(boxed(&lab, &["--box", "HEAD", "sh", "-c", sleep]).spawn().unwrap());
    until("a works", || lab.has("works"));
    let mut b = Kill(boxed(&lab, &["--box", "HEAD", "true"]).spawn().unwrap());
    lab.until_status("waiting  1");
    assert!(lab.status().contains("box "), "{}", lab.status());
    signal(a.0.id(), libc::SIGTERM);
    assert!(!end_of(&mut a.0).success());
    assert!(lab.read("docker.log").contains(&format!("rm --force buildq-box-{}", a.0.id())));
    ok(&mut b);
}

/// Nobody tells docker when buildq is killed, but the other half of buildq does.
#[cfg(target_os = "linux")]
#[test]
fn a_box_goes_also_after_a_hard_kill() {
    for half in ["front", "keeper"] {
        let lab = box_lab(&format!("box-{half}"));
        let a = Kill(boxed(&lab, &["--box", "HEAD", "sh", "-c", "touch $DIR/works; exec sleep 600"]).spawn().unwrap());
        until("it works", || lab.has("works"));
        let pid = if half == "front" { a.0.id() } else { child_of(a.0.id()) };
        signal(pid, libc::SIGKILL);
        let gone = format!("rm --force buildq-box-{}", a.0.id());
        until("the container is gone", || lab.read("docker.log").contains(&gone));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn the_container_of_a_frozen_build_stands_still() {
    let lab = box_lab("box-frozen").set("BUILDQ_SCOPE", "on");
    config(&lab, "threads = 4\nmax_runs = 2\n");
    let mut a = lab.sh("until [ -e $DIR/go ]; do sleep 0.02; done");
    lab.until_status("running  1");
    let wait = "touch $DIR/works; until [ -e $DIR/end ]; do sleep 0.02; done";
    let mut b = Kill(boxed(&lab, &["--box", "HEAD", "sh", "-c", wait]).spawn().unwrap());
    until("b works", || lab.has("works"));
    let scope = fs::read_to_string(format!("/proc/{}/cgroup", child_of(child_of(b.0.id())))).unwrap();
    if !scope.trim_end().ends_with(".scope") {
        return;
    }
    assert!(lab.run(&["set", "max_runs", "1"]).status.success());
    lab.until_status("frozen");
    until("the container stands still", || lab.read("container") == "paused\n");
    lab.touch("go");
    ok(&mut a);
    until("the container goes on", || lab.read("container") == "running\n");
    lab.touch("end");
    ok(&mut b);
}

// ---- the guard -----------------------------------------------------------------

/// A repository in `repo` in which one trusted branch is known, `origin/main`. Its
/// only commit is of somebody who is not trusted.
fn guard_lab(name: &str) -> Lab {
    let lab = Lab::new(name);
    guard_config(&lab, "guard_base = origin/main, upstream/main\n");
    fs::create_dir(lab.dir.join("repo")).unwrap();
    by(&lab, "out", &["init", "--quiet"]);
    by(&lab, "out", &["symbolic-ref", "HEAD", "refs/heads/main"]);
    change(&lab, "out", "one");
    by(&lab, "out", &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    lab
}

fn guard_config(lab: &Lab, more: &str) {
    let text = format!("threads = 4\nmin_free_memory = off\nguard_trusted = ann@example.com, Merge Robot\n{more}");
    fs::write(lab.dir.join("config"), text).unwrap();
}

/// git in `repo`, as AUTHOR or as AUTHOR/COMMITTER.
fn by(lab: &Lab, who: &str, args: &[&str]) -> String {
    let (author, committer) = who.split_once('/').unwrap_or((who, who));
    let mut c = Command::new("git");
    for (k, _) in std::env::vars().filter(|(k, _)| k.starts_with("GIT_")) {
        c.env_remove(k);
    }
    c.args(["-c", "commit.gpgsign=false", "-c", "protocol.file.allow=always"]).args(args);
    c.env("GIT_AUTHOR_NAME", format!("The {author}")).env("GIT_AUTHOR_EMAIL", format!("{author}@example.com"));
    c.env("GIT_COMMITTER_NAME", format!("The {committer}"));
    c.env("GIT_COMMITTER_EMAIL", format!("{committer}@example.com"));
    let out = c.current_dir(lab.dir.join("repo")).stdin(Stdio::null()).output().unwrap();
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A commit with a file of its own. Returns its id.
fn change(lab: &Lab, who: &str, text: &str) -> String {
    fs::write(lab.dir.join("repo").join(text), text).unwrap();
    by(lab, who, &["add", "."]);
    by(lab, who, &["commit", "--quiet", "-m", text]);
    by(lab, who, &["rev-parse", "HEAD"])
}

/// Exit code and messages of buildq in this folder.
fn guarded(lab: &Lab, folder: impl AsRef<Path>, args: &[&str]) -> (Option<i32>, String) {
    let mut c = lab.cmd(args);
    // `join` with a whole path gives that path.
    c.current_dir(lab.dir.join(folder)).stdout(Stdio::piped()).stderr(Stdio::piped());
    let out = output_of(c.spawn().unwrap());
    (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned())
}

#[track_caller]
fn runs(lab: &Lab, folder: impl AsRef<Path>) {
    let (code, err) = guarded(lab, folder, &["sh", "-c", "exit 7"]);
    assert_eq!(code, Some(7), "{err}");
}

#[track_caller]
fn refuses(lab: &Lab, folder: impl AsRef<Path>, why: &str) -> String {
    let (code, err) = guarded(lab, folder, &["sh", "-c", "exit 7"]);
    assert!(code == Some(122) && err.contains("refused: ") && err.contains(why), "{code:?}, not `{why}`: {err}");
    err
}

#[test]
fn the_guard_names_the_commit_and_the_right_call() {
    let lab = guard_lab("guard-names");
    runs(&lab, "repo");
    change(&lab, "ann", "two");
    runs(&lab, "repo");
    fs::remove_dir_all(lab.dir.join("state")).unwrap();
    let id = change(&lab, "out", "three");
    let (code, err) = guarded(&lab, "repo", &["--key", "k", "sh", "-c", "touch $DIR/ran"]);
    assert_eq!(code, Some(122), "{err}");
    let call = format!("buildq --box {} --key k sh -c 'touch $DIR/ran'\n", &id[..12]);
    for part in [&id, "author: The out <out@example.com>", "not in origin/main", &call] {
        assert!(err.contains(part), "{part}: {err}");
    }
    assert!(!lab.has("ran") && !lab.has("state"), "it was in the queue");
    // Newer commits do not hide it, and the newest outside one is named.
    change(&lab, "ann", "four");
    refuses(&lab, "repo", &id);
    let id = change(&lab, "out", "five");
    refuses(&lab, "repo", &format!("{id}\n  author: The out <out@example.com>\n  and 1 more"));
    // Once it is in a trusted branch, all is well. Without the setting too.
    by(&lab, "ann", &["update-ref", "refs/remotes/upstream/main", "HEAD"]);
    runs(&lab, "repo");
    by(&lab, "ann", &["update-ref", "-d", "refs/remotes/upstream/main"]);
    refuses(&lab, "repo", &id);
    fs::write(lab.dir.join("config"), "threads = 4\nmin_free_memory = off\n").unwrap();
    runs(&lab, "repo");
}

#[test]
fn the_guard_looks_at_author_and_committer() {
    let lab = guard_lab("guard-both");
    for who in ["ann/out", "out/ann"] {
        change(&lab, who, "x");
        let err = refuses(&lab, "repo", "author: ");
        assert!(err.contains("committer: "), "{err}");
        by(&lab, "ann", &["reset", "--quiet", "--hard", "origin/main"]);
    }
    change(&lab, "ann", "x");
    runs(&lab, "repo");
}

#[test]
fn a_trusted_merge_does_not_make_the_commits_below_it_trusted() {
    let lab = guard_lab("guard-merge");
    by(&lab, "ann", &["checkout", "--quiet", "-b", "theirs"]);
    let id = change(&lab, "out", "theirs");
    by(&lab, "ann", &["checkout", "--quiet", "main"]);
    change(&lab, "ann", "mine");
    runs(&lab, "repo");
    // Not committed yet, but the files are here.
    by(&lab, "ann", &["merge", "--quiet", "--no-ff", "--no-commit", "theirs"]);
    refuses(&lab, "repo", &id);
    by(&lab, "ann", &["commit", "--quiet", "-m", "merge"]);
    refuses(&lab, "repo", &id);
}

#[test]
fn changes_without_a_commit_are_not_refused() {
    let lab = guard_lab("guard-open");
    fs::write(lab.dir.join("repo/one"), "changed").unwrap();
    fs::write(lab.dir.join("repo/new"), "new").unwrap();
    by(&lab, "ann", &["add", "new"]);
    runs(&lab, "repo");
}

#[test]
fn the_guard_sees_a_detached_head_and_each_worktree() {
    let lab = guard_lab("guard-head");
    let id = change(&lab, "out", "two");
    by(&lab, "ann", &["checkout", "--quiet", "--detach"]);
    refuses(&lab, "repo", &id);
    by(&lab, "ann", &["worktree", "add", "--quiet", "../clean", "origin/main"]);
    runs(&lab, "clean");
    by(&lab, "ann", &["checkout", "--quiet", "origin/main"]);
    runs(&lab, "repo");
    by(&lab, "ann", &["worktree", "add", "--quiet", "../theirs", "main"]);
    fs::create_dir(lab.dir.join("theirs/deep")).unwrap();
    refuses(&lab, "theirs/deep", &id);
    // A worktree whose repository is gone: nobody can tell what this was.
    fs::rename(lab.dir.join("repo"), lab.dir.join("moved")).unwrap();
    refuses(&lab, "theirs", "git rev-parse does not work here");
}

#[test]
fn without_a_repository_or_a_commit_the_guard_is_quiet() {
    let lab = guard_lab("guard-none");
    // The folder of the tests can be in a repository.
    let outside = std::env::temp_dir().join(format!("buildq-guard-{}", std::process::id()));
    fs::create_dir_all(&outside).unwrap();
    runs(&lab, &outside);
    fs::remove_dir_all(&outside).unwrap();
    fs::create_dir(lab.dir.join("empty")).unwrap();
    by(&lab, "ann", &["init", "--quiet", "../empty"]);
    runs(&lab, "empty");
}

#[cfg(unix)]
#[test]
fn a_repository_without_a_working_git_is_refused() {
    let lab = guard_lab("guard-git");
    fs::create_dir(lab.dir.join("bin")).unwrap();
    let path = lab.dir.join("bin").display().to_string();
    let lab = lab.set("PATH", path);
    let (code, err) = guarded(&lab, "repo", &["/bin/sh", "-c", "exit 7"]);
    assert!(code == Some(122) && err.contains("cannot run git"), "{err}");
    lab.script("bin/git", "#!/bin/sh\necho broken >&2\nexit 3\n");
    let (code, err) = guarded(&lab, "repo", &["/bin/sh", "-c", "exit 7"]);
    assert!(code == Some(122) && err.contains("broken"), "{err}");
}

#[test]
fn the_guard_looks_into_a_bare_clone() {
    let lab = guard_lab("guard-bare");
    by(&lab, "ann", &["clone", "--quiet", "--bare", ".", "../bare"]);
    // It has no branches of other repositories, so the first commit counts.
    refuses(&lab, "bare", "no trusted branch is here");
    guard_config(&lab, "guard_base = refs/heads/main\n");
    runs(&lab, "bare");
}

#[test]
fn a_missing_trusted_branch_is_named() {
    let lab = guard_lab("guard-base");
    guard_config(&lab, "guard_base = upstream/main, origin/trunk\n");
    let err = refuses(&lab, "repo", "missing: upstream/main, origin/trunk");
    assert!(err.contains("git fetch") && err.contains("guard_base"), "{err}");
    // Neither a tag nor an own branch of that name takes its place.
    by(&lab, "ann", &["tag", "upstream/main"]);
    by(&lab, "ann", &["branch", "origin/trunk"]);
    refuses(&lab, "repo", "no trusted branch is here");
    guard_config(&lab, "");
    refuses(&lab, "repo", "guard_base names no trusted branch");
    // A project with only trusted commits needs no such branch.
    by(&lab, "ann", &["checkout", "--quiet", "--orphan", "own"]);
    change(&lab, "ann", "own");
    runs(&lab, "repo");
}

#[test]
fn a_shallow_clone_hides_nothing() {
    let lab = guard_lab("guard-shallow");
    change(&lab, "out", "two");
    change(&lab, "ann", "three");
    let from = format!("file://{}/repo", lab.dir.display().to_string().replace('\\', "/"));
    by(&lab, "ann", &["clone", "--quiet", "--depth=1", &from, "../shallow"]);
    // Its only commit is in origin/main.
    runs(&lab, "shallow");
    guard_config(&lab, "guard_base = upstream/main\n");
    refuses(&lab, "shallow", "git fetch --unshallow");
    let head = by(&lab, "ann", &["rev-parse", "HEAD"]);
    guard_config(&lab, &format!("guard_allow = {head}\n"));
    runs(&lab, "shallow");
}

#[test]
fn a_commit_that_the_owner_has_read_may_run() {
    let lab = guard_lab("guard-allow");
    let base = "guard_base = origin/main\n";
    let first = change(&lab, "out", "two");
    let read = change(&lab, "out", "three");
    guard_config(&lab, &format!("{base}guard_allow = {read} # read\n"));
    runs(&lab, "repo");
    change(&lab, "ann", "four");
    runs(&lab, "repo");
    // Not what comes later, and not a state from before that nobody has read.
    let later = change(&lab, "out", "five");
    refuses(&lab, "repo", &later);
    by(&lab, "ann", &["checkout", "--quiet", &first]);
    refuses(&lab, "repo", &first);
}

#[cfg(unix)]
#[test]
fn the_repository_and_the_environment_cannot_mislead_the_guard() {
    let lab = guard_lab("guard-tricks");
    by(&lab, "ann", &["clone", "--quiet", ".", "../other"]);
    let id = change(&lab, "out", "two");
    let spy = lab.script("spy", &format!("#!/bin/sh\necho \"$0 $*\" >>'{}'\n", lab.dir.join("spied").display()));
    for (name, value) in [
        ("core.fsmonitor", &*spy),
        ("core.hooksPath", &lab.dir.display().to_string()),
        ("core.pager", &spy),
        ("pager.rev-list", "true"),
        ("diff.external", &spy),
        ("gpg.program", &spy),
        ("log.showSignature", "true"),
        ("alias.rev-list", &format!("!{spy}")),
        ("alias.rev-parse", &format!("!{spy}")),
    ] {
        by(&lab, "ann", &["config", name, value]);
    }
    refuses(&lab, "repo", &id);
    assert!(!lab.has("spied"), "{}", lab.read("spied"));
    // A local change of the history.
    let mine = by(&lab, "ann", &["commit-tree", "HEAD^{tree}", "-p", "origin/main", "-m", "mine"]);
    by(&lab, "ann", &["update-ref", &format!("refs/replace/{id}"), &mine]);
    refuses(&lab, "repo", &id);
    let other = lab.dir.join("other/.git").display().to_string();
    let lab = lab
        .set("GIT_DIR", other)
        .set("GIT_PAGER", &spy)
        .set("GIT_EXTERNAL_DIFF", &spy)
        .set("GIT_CONFIG_COUNT", 1)
        .set("GIT_CONFIG_KEY_0", "core.bare")
        .set("GIT_CONFIG_VALUE_0", "nonsense")
        .set("BUILDQ_GUARD_TRUSTED", "off");
    refuses(&lab, "repo", &id);
    assert!(!lab.has("spied"), "{}", lab.read("spied"));
}

#[test]
fn the_guard_looks_at_the_folder_that_the_command_names() {
    let lab = guard_lab("guard-cd");
    by(&lab, "ann", &["worktree", "add", "--quiet", "--detach", "../theirs"]);
    by(&lab, "ann", &["checkout", "--quiet", "-b", "work"]);
    let id = change(&lab, "out", "two");
    by(&lab, "ann", &["checkout", "--quiet", "main"]);
    runs(&lab, "repo");
    let mut there = Command::new("git");
    let there = there.args(["checkout", "--quiet", "work"]).current_dir(lab.dir.join("theirs"));
    assert!(there.status().unwrap().success());
    let (code, err) = guarded(&lab, "repo", &["sh", "-c", "cd ../theirs && exit 7"]);
    assert!(code == Some(122) && err.contains(&id), "{err}");
    // The path has quotes when it needs them, as on Windows.
    assert!(err.replace("theirs' &&", "theirs &&").contains("theirs && buildq --box "), "{err}");
    assert!(err.contains(" sh -c 'exit 7'") && !err.contains(r"\\?\"), "{err}");
    let (code, err) = guarded(&lab, "repo", &["git", "-C", "../theirs", "status"]);
    assert!(code == Some(122) && err.contains(&id), "{err}");
    assert_eq!(guarded(&lab, "repo", &["sh", "-c", "cd ../nowhere; exit 7"]).0, Some(7));
    // README.md says that this one is not seen. A buildq inside sees it.
    assert_eq!(guarded(&lab, "repo", &["sh", "-c", "x=../theirs; cd $x && exit 7"]).0, Some(7));
    let me = env!("CARGO_BIN_EXE_buildq").replace('\\', "/");
    let inner = format!("x=../theirs; cd $x && '{me}' true");
    assert_eq!(guarded(&lab, "repo", &["sh", "-c", &inner]).0, Some(122));
}

#[cfg(target_os = "linux")]
#[test]
fn the_guard_lets_a_box_through() {
    let lab = box_lab("guard-box");
    guard_config(&lab, "");
    refuses(&lab, "repo", "guard_base names no trusted branch");
    let (code, err) = guarded(&lab, "repo", &["--box", "HEAD", "sh", "-c", "exit 7"]);
    assert_eq!(code, Some(7), "{err}");
}

#[test]
fn set_keeps_the_file_the_link_and_the_changes_of_others() {
    let lab = Lab::new("set");
    let real = lab.dir.join("elsewhere");
    fs::create_dir(&real).unwrap();
    let text = "# my file\nthreads = 2   # two\nfuture_thing = 1\n\nmax_runs = 1\n";
    fs::write(real.join("my-config"), text).unwrap();
    #[cfg(unix)]
    fs::set_permissions(real.join("my-config"), fs::Permissions::from_mode(0o640)).unwrap();
    fs::remove_file(lab.dir.join("config")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(real.join("my-config"), lab.dir.join("config")).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(real.join("my-config"), lab.dir.join("config")).unwrap();
    assert!(lab.run(&["set", "threads", "1"]).status.success());
    let now = || fs::read_to_string(real.join("my-config")).unwrap();
    assert_eq!(now(), text.replace("threads = 2 ", "threads = 1 "));
    assert!(lab.dir.join("config").is_symlink());
    assert_eq!(fs::read_to_string(real.join("my-config.bak")).unwrap(), text);
    #[cfg(unix)]
    assert_eq!(fs::metadata(real.join("my-config")).unwrap().permissions().mode() & 0o777, 0o640);

    let before = now();
    for bad in [
        ["threads", "0"],
        ["threads", "100000"],
        ["max_runs", "2"],
        ["disk_pressure_low", "20"],
        ["memory_pressure_high", "0"],
        ["disk_temp_high", "60"],
        ["disk_temp_low", "5"],
        ["paused", "maybe"],
        ["dir", "/x"],
        ["threads", "1\nmax_runs = 9"],
    ] {
        let out = lab.run(&["set", bad[0], bad[1]]);
        assert_eq!(out.status.code(), Some(125), "{bad:?}");
        let err = String::from_utf8(out.stderr).unwrap();
        assert!(err.starts_with("buildq: ") && err.contains(bad[0]), "{err}");
    }
    assert_eq!(now(), before);

    // Many at the same time: every change is there at the end.
    let changes = [
        ("disk_pressure_high", "31"),
        ("disk_pressure_low", "2"),
        ("memory_pressure_high", "32"),
        ("memory_pressure_low", "3"),
        ("disk_temp_high", "80"),
        ("disk_temp_low", "70"),
        ("min_free_memory", "1M"),
        ("max_load", "12.5"),
        ("processors_per_run", "3"),
        ("min_free_processors", "2"),
        ("max_threads_per_run", "1"),
        ("paused", "off"),
    ];
    let mut all: Vec<_> = changes.iter().map(|(n, v)| lab.start(&["set", n, v])).collect();
    all.iter_mut().for_each(ok);
    for (n, v) in changes {
        assert!(now().contains(&format!("\n{n} = {v}\n")), "{n}: {}", now());
    }
    let list = String::from_utf8(lab.run(&["set"]).stdout).unwrap();
    assert!(list.contains("disk_pressure_high     31") && list.contains("unknown setting `future_thing`"), "{list}");
    let left: Vec<_> = fs::read_dir(&real).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(left.len(), 2, "{left:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_build_sees_only_its_processors() {
    let lab = Lab::new("processors");
    let count = |lab: &Lab| {
        let out = lab.run(&["nproc"]);
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap().trim().parse::<usize>().unwrap()
    };
    let all = count(&lab);
    let lab = lab.set("BUILDQ_PROCESSORS_PER_RUN", 1);
    assert_eq!(count(&lab), 1);
    // More than there are changes nothing.
    let lab = lab.set("BUILDQ_PROCESSORS_PER_RUN", 1000);
    assert_eq!(count(&lab), all);
}

#[cfg(target_os = "linux")]
#[test]
fn builds_that_start_together_get_other_processors() {
    let lab = Lab::new("side-by-side").set("BUILDQ_PROCESSORS_PER_RUN", 1);
    let text = "grep Cpus_allowed_list /proc/self/status >$DIR/$0.new; mv $DIR/$0.new $DIR/$0; \
                until test -e $DIR/go; do sleep 0.05; done";
    let mut both = [lab.start(&["sh", "-c", text, "a"]), lab.start(&["sh", "-c", text, "b"])];
    until("both run", || lab.has("a") && lab.has("b"));
    fs::write(lab.dir.join("go"), "").unwrap();
    both.iter_mut().for_each(ok);
    assert_ne!(lab.read("a"), lab.read("b"));
}

// ---- real cargo ----------------------------------------------------------------

/// Counts compiler processes; each one waits until PEAK of them ran at once.
const WRAPPER: &str = r#"#!/bin/bash
case " $* " in *" --crate-name part"*) ;; *) exec "$@" ;; esac
echo "+ cargo $$" >>"$DIR/log"
for ((t = 0; t < 600; t++)); do
    awk -v p="$PEAK" '{ c += ($1 == "+") ? 1 : -1; if (c >= p) f = 1 } END { exit !f }' "$DIR/log" && break
    sleep 0.05
done
"$@"; code=$?
echo "- cargo $$" >>"$DIR/log"
exit $code
"#;

fn cargo_builds(lab: Lab, builds: usize, peak: usize) -> i32 {
    let lab = lab.set("PEAK", peak);
    let wrapper = if cfg!(windows) { stand_in().display().to_string() } else { lab.script("wrapper.sh", WRAPPER) };
    let lab = lab.set("RUSTC_WRAPPER", wrapper).set("CARGO_NET_OFFLINE", true);
    for i in 0..8 {
        let part = lab.dir.join(format!("part{i}"));
        fs::create_dir_all(part.join("src")).unwrap();
        fs::write(part.join("Cargo.toml"), format!("[package]\nname = \"part{i}\"\nedition = \"2021\"\n")).unwrap();
        fs::write(part.join("src/lib.rs"), "pub fn f() {}\n").unwrap();
    }
    fs::write(lab.dir.join("Cargo.toml"), "[workspace]\nmembers = [\"part*\"]\nresolver = \"2\"\n").unwrap();
    let manifest = lab.dir.join("Cargo.toml").display().to_string();
    let cargo = std::env::var("CARGO").unwrap_or("cargo".into());
    let mut all: Vec<_> = (0..builds)
        .map(|i| {
            let target = lab.dir.join(format!("out{i}")).display().to_string();
            lab.start(&[&cargo, "build", "-q", "--manifest-path", &manifest, "--target-dir", &target])
        })
        .collect();
    all.iter_mut().for_each(ok);
    assert_eq!(lab.read("log").matches('+').count(), 8 * builds);
    lab.peak(None)
}

#[test]
fn one_cargo_uses_the_whole_pool() {
    assert_eq!(cargo_builds(Lab::new("cargo-1"), 1, 4), 4);
}

#[test]
fn three_cargos_stay_inside_the_pool() {
    assert_eq!(cargo_builds(Lab::new("cargo-3"), 3, 4), 4);
}
