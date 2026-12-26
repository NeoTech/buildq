//! Runs the real program with small stand-in builds.
//!
//! The tests do not measure time. The stand-in builds write `+` and `-` lines
//! to one log, so the order of the lines shows how many steps ran at once. A
//! step that must see others beside it waits for them (and gives up late).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use std::fs;
use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

mod system;
use system::{alive, child_of, end_of, open_files, output_of, server, ticks};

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
    read -r -n1 -t "${4:-0.1}" -u3 || continue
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
        if cfg!(target_os = "macos") {
            // Its bash is too old for STEPS.
            lab.script("steps.sh", &format!("#!/bin/sh\nexec '{}' steps \"$@\"\n", system::stand_in().display()));
        } else {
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
            .env("BUILDQ_LOG", self.dir.join("runs.log"))
            .envs(self.env.iter().cloned())
            .stdin(Stdio::null());
        c
    }

    fn start(&self, args: &[&str]) -> Kill {
        Kill(self.cmd(args).spawn().unwrap())
    }

    fn steps(&self, name: &str, steps: usize, peak: usize) -> Kill {
        let script = self.dir.join("steps.sh").display().to_string();
        self.start(&[&script, name, &steps.to_string(), &peak.to_string()])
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

fn signal(pid: u32, sig: i32) {
    assert_eq!(unsafe { libc::kill(pid as i32, sig) }, 0);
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
    let script = lab.dir.join("steps.sh").display().to_string();
    let _a = lab.start(&[&script, "a", "100000", "4", "600"]);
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
    let script = lab.dir.join("steps.sh").display().to_string();
    let _a = lab.start(&[&script, "a", "100000", "4", "600"]);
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
        let script = lab.dir.join("steps.sh").display().to_string();
        // Steps follow each other without a gap, as when a build only links.
        let _a = lab.start(&[&script, "a", "100000", "4", "600"]);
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

#[test]
fn threads_come_back_after_kill_9() {
    let lab = Lab::new("kill9");
    for victim in ["front", "keeper", "command"] {
        fs::write(lab.dir.join("log"), "").unwrap();
        let mut a = lab.steps(victim, 100_000, 4);
        until("it uses all threads", || lab.peak(None) == 4);
        let front = a.0.id();
        let keeper = child_of(front);
        let pid = match victim {
            "front" => front,
            "keeper" => keeper,
            _ => child_of(keeper),
        };
        signal(pid, libc::SIGKILL);
        assert_eq!(end_of(&mut a.0).signal(), Some(libc::SIGKILL));
        lab.until_status("threads  0 of 4");
        lab.until_status("running  0");
        for p in lab.step_pids() {
            until("no step is left", || !alive(p));
        }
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
    let ticks = |k: &Kill| ticks(child_of(k.0.id()));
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
#[cfg(target_os = "macos")]
#[test]
fn a_setting_that_does_nothing_here_says_so() {
    let lab = Lab::new("no-effect").set("BUILDQ_MEMORY_MAX", "50M");
    let out = lab.run(&["echo", "hi"]);
    assert_eq!(out.stdout, b"hi\n");
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.lines().count() == 1 && err.contains("memory_max does nothing here"), "{err}");
    let out = String::from_utf8(lab.run(&["set", "disk_pressure_high", "30"]).stdout).unwrap();
    assert!(out.contains("does nothing here"), "{out}");
    let out = String::from_utf8(lab.run(&["set"]).stdout).unwrap();
    assert!(out.contains("macOS does not measure disk pressure"), "{out}");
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

#[test]
fn ctrl_c_on_a_terminal() {
    let lab = Lab::new("ctrl-c");
    let (mut a, mut b) = (0, 0);
    let null = std::ptr::null_mut();
    assert_eq!(unsafe { libc::openpty(&mut a, &mut b, null, null.cast(), null.cast()) }, 0);
    let (mut term, side) = unsafe { (fs::File::from_raw_fd(a), fs::File::from_raw_fd(b)) };
    let text = "trap 'echo x >>$DIR/ints; [ $(wc -l <$DIR/ints) -lt 13 ] || exit 3' INT
        [ -t 0 ] && read -r line && [ \"$line\" = hello ] && touch $DIR/up
        n=0; while [ $n -lt 600 ]; do sleep 0.1; n=$((n + 1)); done";
    let mut c = lab.cmd(&["bash", "-c", text]);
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
    // Longer than buildq waits to see who sent it.
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(lab.read("ints").lines().count(), 12, "each Ctrl-C arrives once");
    assert!(k.0.try_wait().unwrap().is_none());
    // The terminal did not send this one, so only buildq can pass it on.
    signal(k.0.id(), libc::SIGINT);
    assert_eq!(end_of(&mut k.0).code(), Some(3));
}

/// Also while buildq forks, waits in line or starts the command.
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
    let script = lab.dir.join("steps.sh").display().to_string();
    // It sleeps in read(), as cargo does.
    lab.start(&[&script, name, "100000", peak, "600"])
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
    let lab = Lab::new("resize-one");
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
    assert_eq!(lab.peak_from_here(|| more_steps(&lab, "a", 10)), 4);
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

#[test]
fn set_keeps_the_file_the_link_and_the_changes_of_others() {
    let lab = Lab::new("set");
    let real = lab.dir.join("elsewhere");
    fs::create_dir(&real).unwrap();
    let text = "# my file\nthreads = 2   # two\nfuture_thing = 1\n\nmax_runs = 1\n";
    fs::write(real.join("my-config"), text).unwrap();
    fs::set_permissions(real.join("my-config"), fs::Permissions::from_mode(0o640)).unwrap();
    fs::remove_file(lab.dir.join("config")).unwrap();
    std::os::unix::fs::symlink(real.join("my-config"), lab.dir.join("config")).unwrap();
    assert!(lab.run(&["set", "threads", "1"]).status.success());
    let now = || fs::read_to_string(real.join("my-config")).unwrap();
    assert_eq!(now(), text.replace("threads = 2 ", "threads = 1 "));
    assert!(lab.dir.join("config").is_symlink());
    assert_eq!(fs::read_to_string(real.join("my-config.bak")).unwrap(), text);
    assert_eq!(fs::metadata(real.join("my-config")).unwrap().permissions().mode() & 0o777, 0o640);

    let before = now();
    for bad in [
        ["threads", "0"],
        ["threads", "100000"],
        ["max_runs", "2"],
        ["disk_pressure_low", "20"],
        ["memory_pressure_high", "0"],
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
        ("min_free_memory", "1M"),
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
    let wrapper = lab.script("wrapper.sh", WRAPPER);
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
