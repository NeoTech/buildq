//! The cluster: several buildq "machines" on one computer.
//!
//! Each machine has its own config, state folder and copies, and all of them talk
//! over the loopback address only: nothing leaves the computer, and the real
//! queue of the computer does not notice them.
//!
//! Only on Linux: the machines find each other with a broadcast on the loopback
//! address, and the tests look at processes through /proc. On macOS and Windows the
//! unit tests of `src/cluster` run, and no test here.
#![cfg(all(feature = "cluster", target_os = "linux"))]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream, UdpSocket};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod system;
use system::{alive, end_of, keeper, kill_hard, output_of, signal};

const LATE: Duration = Duration::from_secs(90);

struct Kill(Child);

impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn until(what: &str, mut ok: impl FnMut() -> bool) {
    let begin = Instant::now();
    while !ok() {
        assert!(begin.elapsed() < LATE, "never happened: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A place for the machines of one test, and a UDP port that only this test uses.
struct Lab {
    dir: PathBuf,
    port: u16,
}

impl Lab {
    fn new(name: &str) -> Lab {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("cluster-{name}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // A port that is free now. Announcements of this test stay on it.
        let port = UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        Lab { dir, port }
    }

    /// A machine with these extra lines in its config. It is in no cluster yet.
    fn machine(&self, name: &str, config: &str) -> Machine {
        let dir = self.dir.join(name);
        fs::create_dir_all(dir.join("pressure")).unwrap();
        for what in ["io", "memory"] {
            let line = |n| format!("{n} avg10=0.00 avg60=0.00 avg300=0.00 total=5\n");
            fs::write(dir.join("pressure").join(what), line("some") + &line("full")).unwrap();
        }
        let text = format!(
            "threads = 4\nmax_threads_per_run = 4\nmax_runs = 2\nmin_free_memory = off\ncluster_port = {}\n\
             cluster_bind = 127.0.0.1\ncluster_broadcast = 127.255.255.255\ncluster_name = {name}\n\
             cluster_dir = {}\ncluster_min_free_disk = 0\n{config}\n",
            self.port,
            dir.join("copies").display()
        );
        fs::write(dir.join("config"), text).unwrap();
        Machine { dir, lab: self.dir.clone(), name: name.into(), env: Vec::new() }
    }

    /// Machines of one cluster: the first makes it, the others join with its code.
    fn cluster<const N: usize>(&self, machines: [(&str, &str); N]) -> [Machine; N] {
        let all = machines.map(|(name, config)| self.machine(name, config));
        let made = all[0].run(&["cluster", "new"]);
        assert!(made.status.success(), "{made:?}");
        let code = all[0].text(&["cluster", "code"]);
        for m in &all[1..] {
            m.join(&code).unwrap();
        }
        all
    }

    /// A tree with these files. Not a repository, and below none.
    fn tree(&self, name: &str, files: &[(&str, &str)]) -> PathBuf {
        let tree = self.dir.join(name);
        for (path, text) in files {
            fs::create_dir_all(tree.join(path).parent().unwrap()).unwrap();
            fs::write(tree.join(path), text).unwrap();
        }
        fs::create_dir_all(&tree).unwrap();
        tree
    }
}

struct Machine {
    dir: PathBuf,
    lab: PathBuf,
    name: String,
    env: Vec<(String, String)>,
}

impl Machine {
    fn set(mut self, name: &str, value: &str) -> Machine {
        self.env.push((name.into(), value.into()));
        self
    }

    fn add_config(&self, line: &str) {
        let old = fs::read_to_string(self.dir.join("config")).unwrap();
        fs::write(self.dir.join("config.new"), format!("{old}{line}\n")).unwrap();
        fs::rename(self.dir.join("config.new"), self.dir.join("config")).unwrap();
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
            .current_dir(&self.dir)
            .env("BUILDQ_CONFIG", self.dir.join("config"))
            .env("BUILDQ_DIR", self.dir.join("state"))
            .env("BUILDQ_PRESSURE_DIR", self.dir.join("pressure"))
            .env("BUILDQ_SENSOR_DIR", self.dir.join("sensors"))
            .env("BUILDQ_LOADAVG", self.dir.join("load"))
            .env("BUILDQ_PROCSTAT", self.dir.join("stat"))
            .env("BUILDQ_LOG", self.dir.join("runs.log"))
            // The lab is inside the repository of buildq. Its trees are not a part of it.
            .env("GIT_CEILING_DIRECTORIES", &self.lab)
            .envs(self.env.iter().cloned())
            .stdin(Stdio::null());
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        output_of(self.cmd(args).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap())
    }

    /// What a command prints, which must end well.
    fn text(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn join(&self, code: &str) -> Result<String, String> {
        let mut c = self
            .cmd(&["cluster", "join"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(code.as_bytes()).unwrap();
        let out = output_of(c);
        let text = |b: Vec<u8>| String::from_utf8(b).unwrap();
        if out.status.success() {
            Ok(text(out.stdout))
        } else {
            Err(text(out.stderr))
        }
    }

    /// Start `buildq cluster serve` and wait until it listens.
    fn serve(&self) -> Kill {
        let _ = fs::remove_file(self.dir.join("state/cluster/peers"));
        let log = fs::File::create(self.dir.join("serve.log")).unwrap();
        let serve = Kill(self.cmd(&["cluster", "serve"]).stderr(log).spawn().unwrap());
        until(&format!("{} serves", self.name), || self.dir.join("state/cluster/peers").exists());
        serve
    }

    /// The TCP port of the serve program of this machine.
    fn port(&self) -> u16 {
        let list = fs::read_to_string(self.dir.join("state/cluster/peers")).unwrap();
        list.split('\t').next().unwrap().parse().unwrap()
    }

    fn machines(&self) -> String {
        self.text(&["cluster"])
    }

    /// Wait until this machine has found these others as members.
    fn knows(&self, others: &[&Machine]) {
        until(&format!("{} finds the others", self.name), || {
            let list = self.machines();
            others
                .iter()
                .all(|o| list.lines().any(|l| l.starts_with(&format!("  {} ", o.name)) && l.contains("threads")))
        });
    }

    fn serve_log(&self) -> String {
        fs::read_to_string(self.dir.join("serve.log")).unwrap_or_default()
    }

    /// A build that fills this machine: with `max_runs = 1`, the next one must wait.
    fn busy(&self) -> Kill {
        let up = self.dir.join("busy-up");
        let _ = fs::remove_file(&up);
        let build = Kill(self.cmd(&["sh", "-c", &format!("touch {}; exec sleep 600", up.display())]).spawn().unwrap());
        until("the machine is busy", || up.exists());
        build
    }

    /// A build in this tree that may go to another machine.
    fn build(&self, tree: &Path, args: &[&str]) -> Child {
        let mut c = self.cmd(args);
        c.current_dir(tree).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()
    }

    fn copies(&self) -> Vec<PathBuf> {
        let all = fs::read_dir(self.dir.join("copies/trees")).map(|d| d.flatten().map(|e| e.path()).collect());
        all.unwrap_or_default()
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// A caller that is full, and a helper that it found by itself.
fn pair(lab: &Lab) -> ([Machine; 2], [Kill; 3]) {
    let [caller, helper] = lab.cluster([("caller", "max_runs = 1"), ("helper", "")]);
    let (a, b) = (caller.serve(), helper.serve());
    caller.knows(&[&helper]);
    let busy = caller.busy();
    ([caller, helper], [a, b, busy])
}

// ---- the way there and back ---------------------------------------------------------

#[test]
fn a_full_machine_sends_a_build_to_a_helper() {
    let lab = Lab::new("sends");
    let ([caller, helper], _running) = pair(&lab);
    let tree = lab.tree("tree", &[("data/a.txt", "from the caller\n"), ("sub/here", "")]);
    // A repository: its root is the tree, wherever below it the build starts.
    git(&tree, &["init", "--quiet"]);
    let where_file = lab.dir.join("where");
    let script = format!(
        "cat ../data/a.txt; echo to stderr >&2; pwd > {}; mkdir -p ../out/deep; echo made > ../out/deep/result.txt; \
         echo other > ../not-asked.txt; exit 7",
        where_file.display()
    );
    let build = caller.build(&tree.join("sub"), &["--anywhere", "--result", "out", "sh", "-c", &script]);
    let out = output_of(build);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(7), "{err}");
    assert_eq!(text(&out.stdout), "from the caller\n");
    assert!(err.contains("to stderr") && err.contains("runs on helper: sent 2 of 2 files"), "{err}");
    // It ran in the copy on the helper, in the same folder below the root.
    let ran_in = fs::read_to_string(&where_file).unwrap();
    let copy = helper.copies().pop().unwrap();
    assert_eq!(Path::new(ran_in.trim()), copy.join("src/sub").canonicalize().unwrap());
    // The named result came back, and only that.
    assert_eq!(fs::read_to_string(tree.join("out/deep/result.txt")).unwrap(), "made\n");
    assert!(!tree.join("not-asked.txt").exists() && err.contains("1 result files came back"), "{err}");
    // Both logs know it, and each machine lists the other one.
    assert!(caller.dir.join("runs.log").exists());
    let log = fs::read_to_string(caller.dir.join("runs.log")).unwrap();
    assert!(log.contains("exit=7") && log.contains("on helper: sh -c"), "{log}");
    assert!(fs::read_to_string(helper.dir.join("runs.log")).unwrap().contains("key=cluster-"));
    assert!(helper.serve_log().contains("a build of `caller` starts"), "{}", helper.serve_log());
    helper.knows(&[&caller]);
    let status = caller.text(&["--status"]);
    assert!(status.contains("cluster  helps as `caller`") && status.contains("  helper "), "{status}");
    if cfg!(feature = "tui") {
        let picture = text(&caller.cmd(&["top", "--once"]).env("COLUMNS", "150").output().unwrap().stdout);
        assert!(picture.contains("helps as `caller`") && picture.contains("helper "), "{picture}");
    }
}

#[test]
fn a_build_stays_when_this_machine_has_room_or_nobody_allowed_it() {
    let lab = Lab::new("stays");
    let [caller, helper] = lab.cluster([("caller", "max_runs = 1"), ("helper", "")]);
    let _serving = (caller.serve(), helper.serve());
    caller.knows(&[&helper]);
    let tree = lab.tree("tree", &[("a", "")]);
    let here = |out: Output| {
        assert!(out.status.success(), "{out:?}");
        text(&out.stdout).trim() == tree.canonicalize().unwrap().to_str().unwrap()
    };
    // Room here: it does not go.
    assert!(here(output_of(caller.build(&tree, &["--anywhere", "pwd"]))));
    // Full, but nobody said that it may go: it waits for its turn here.
    let busy = caller.busy();
    let waits = caller.build(&tree, &["pwd"]);
    until("it waits", || caller.text(&["--status"]).contains("waiting  1"));
    std::thread::sleep(Duration::from_secs(2));
    assert!(helper.copies().is_empty());
    drop(busy);
    assert!(here(output_of(waits)));
    // The project allows this command, and a variable forbids it again.
    fs::write(tree.join(".buildq"), "anywhere = pwd\n").unwrap();
    let busy = caller.busy();
    assert!(!here(output_of(caller.build(&tree, &["pwd"]))));
    let stay =
        caller.cmd(&["pwd"]).current_dir(&tree).env("BUILDQ_ANYWHERE", "off").stdout(Stdio::piped()).spawn().unwrap();
    until("it waits", || caller.text(&["--status"]).contains("waiting  1"));
    drop(busy);
    assert!(here(output_of(stay)));
    // A box never goes: buildq says so, and then says what a box needs.
    let boxed = output_of(caller.build(&tree, &["--anywhere", "--box", "HEAD", "pwd"]));
    assert!(text(&boxed.stderr).contains("a build in a box is never sent"), "{boxed:?}");
}

#[test]
fn the_work_of_the_owner_goes_first_on_a_helper() {
    let lab = Lab::new("first");
    let ([caller, helper], mut running) = pair(&lab);
    let tree = lab.tree("tree", &[("a", "")]);
    // The helper has a free place, but one of its own builds waits (for its key).
    let hold = helper.cmd(&["--key", "k", "sleep", "600"]).spawn().map(Kill).unwrap();
    until("the helper runs one", || helper.text(&["--status"]).contains("running  1"));
    let waiting = helper.cmd(&["--key", "k", "true"]).spawn().map(Kill).unwrap();
    until("and one waits there", || helper.text(&["--status"]).contains("waiting  1"));
    let build = caller.build(&tree, &["--anywhere", "pwd"]);
    until("the caller asked", || !helper.serve_log().is_empty() || caller.text(&["--status"]).contains("waiting  1"));
    std::thread::sleep(Duration::from_secs(4));
    assert!(helper.copies().is_empty(), "a guest came before the owner's build");
    // The caller is free again: the build runs there, and says why it did not go.
    running[2].0.kill().unwrap();
    let out = output_of(build);
    assert_eq!(text(&out.stdout).trim(), tree.canonicalize().unwrap().to_str().unwrap());
    assert!(text(&out.stderr).contains("helper: has waiting builds of its own"), "{out:?}");
    drop((hold, waiting));
}

#[test]
fn a_list_of_addresses_finds_a_helper_where_no_announcement_arrives() {
    let lab = Lab::new("list");
    let other = Lab::new("list-other-port");
    // Another UDP port: the two never hear each other. No serve program on the caller.
    let helper = other.machine("helper", "");
    let caller = lab.machine("caller", "max_runs = 1");
    assert!(helper.run(&["cluster", "new"]).status.success());
    caller.join(&helper.text(&["cluster", "code"])).unwrap();
    let _serving = helper.serve();
    caller.add_config(&format!("cluster_peers = 127.0.0.1:{}", helper.port()));
    let tree = lab.tree("tree", &[("a", "x")]);
    let _busy = caller.busy();
    let out = output_of(caller.build(&tree, &["--anywhere", "cat", "a"]));
    assert!(out.status.success() && text(&out.stdout) == "x", "{out:?}");
    assert!(text(&out.stderr).contains("runs on 127.0.0.1:"), "{out:?}");
    assert!(caller.machines().contains("does not run here"));
}

// ---- trust -----------------------------------------------------------------------------

#[test]
fn the_secret_is_private_and_easy_to_pass_on() {
    let lab = Lab::new("secret");
    let a = lab.machine("a", "");
    let b = lab.machine("b", "");
    assert!(a.machines().contains("in no cluster"));
    let none = a.run(&["cluster", "serve"]);
    assert!(!none.status.success() && text(&none.stderr).contains("in no cluster"), "{none:?}");
    let made = a.text(&["cluster", "new"]);
    let code = a.text(&["cluster", "code"]);
    assert!(code.starts_with("bq1-") && made.contains(code.trim()), "{made}");
    let file = a.dir.join("cluster-secret");
    assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(!a.run(&["cluster", "new"]).status.success(), "a second cluster would lock the others out");
    // Wrong codes, then the right one, typed with spaces.
    assert!(b.join("bq1-nonsense").unwrap_err().contains("not the code"));
    let mut typo: Vec<char> = code.trim().chars().collect();
    typo[20] = if typo[20] == 'a' { 'b' } else { 'a' };
    assert!(b.join(&typo.iter().collect::<String>()).unwrap_err().contains("typing mistake"));
    assert!(!b.dir.join("cluster-secret").exists());
    b.join(&format!("  {}\n", code.trim().replace('-', " ").to_uppercase())).unwrap();
    assert_eq!(b.text(&["cluster", "code"]), code);
    // Nothing that a person looks at often shows it.
    let (mut serving, _b) = (a.serve(), b.serve());
    a.knows(&[&b]);
    let shown = a.text(&["--status"])
        + &a.machines()
        + &a.serve_log()
        + &fs::read_to_string(a.dir.join("state/cluster/peers")).unwrap();
    assert!(!shown.contains(&code.trim()[4..14]), "{shown}");
    // A secret that others can read is refused.
    fs::set_permissions(b.dir.join("cluster-secret"), fs::Permissions::from_mode(0o644)).unwrap();
    assert!(text(&b.run(&["cluster", "code"]).stderr).contains("can be read by others"));
    // One serve program for each user. Leaving ends it by itself.
    let twice = a.run(&["cluster", "serve"]);
    assert!(!twice.status.success() && text(&twice.stderr).contains("runs already"), "{twice:?}");
    assert!(a.run(&["cluster", "leave"]).status.success() && !file.exists());
    assert!(end_of(&mut serving.0).success());
    assert!(!a.run(&["cluster", "leave"]).status.success());
}

fn talk(port: u16, bytes: &[u8], wait: Duration) -> (Vec<u8>, bool) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    // The helper may close while we still write: that is an answer too.
    let _ = s.write_all(bytes);
    s.set_read_timeout(Some(wait)).unwrap();
    let mut answer = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        match s.read(&mut buffer) {
            Ok(0) => return (answer, true),
            Ok(n) => answer.extend(&buffer[..n]),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                return (answer, false)
            }
            Err(_) => return (answer, true),
        }
    }
}

#[test]
fn a_stranger_gets_no_answer_and_no_work_done() {
    let lab = Lab::new("stranger");
    let [helper] = lab.cluster([("helper", "")]);
    let _serving = helper.serve();
    let port = helper.port();
    let greeting = b"buildqc\x01";
    let short = Duration::from_secs(3);
    // Something that is not buildq, and a very long nothing.
    for garbage in [&b"GET / HTTP/1.1\r\n\r\n"[..], &[0xff; 70_000], &[0u8; 8]] {
        let (answer, closed) = talk(port, garbage, short);
        // The greeting, or not even that when the helper closed before it read all.
        assert!(closed && greeting.starts_with(&answer), "{} bytes of garbage: {answer:?}", garbage.len());
    }
    // The right greeting, and then a handshake that the secret did not make: every
    // length, also the longest that the two bytes can say.
    for length in [0usize, 1, 31, 48, 49, 1000, 65535] {
        let mut bytes = greeting.to_vec();
        bytes.extend((length as u16).to_be_bytes());
        bytes.extend(std::iter::repeat_n(0x41, length));
        let (answer, closed) = talk(port, &bytes, short);
        assert!(closed && greeting.starts_with(&answer), "handshake of {length} bytes: {} bytes back", answer.len());
    }
    // A handshake that announces more than it sends, and then is silent: closed after 5 s.
    let begin = Instant::now();
    let (answer, closed) = talk(port, b"buildqc\x01\xff\xff half", Duration::from_secs(15));
    assert!(closed && answer == greeting && begin.elapsed() < Duration::from_secs(10), "{:?}", begin.elapsed());
    // Many of them at once do not keep a member out.
    let silent: Vec<TcpStream> = (0..100).map(|_| TcpStream::connect(("127.0.0.1", port)).unwrap()).collect();
    std::thread::sleep(Duration::from_secs(6));
    drop(silent);

    // A machine of another cluster, with the right address.
    let other = lab.machine("other", &format!("max_runs = 1\ncluster_peers = 127.0.0.1:{port}"));
    assert!(other.run(&["cluster", "new"]).status.success());
    let tree = lab.tree("tree", &[("a", "")]);
    let marker = lab.dir.join("ran");
    let busy = other.busy();
    let build = other.build(&tree, &["--anywhere", "sh", "-c", &format!("pwd >> {}", marker.display())]);
    std::thread::sleep(Duration::from_secs(5));
    assert!(!marker.exists() && helper.copies().is_empty(), "the helper worked for a stranger");
    drop(busy);
    let out = output_of(build);
    assert!(text(&out.stderr).contains("has another secret"), "{out:?}");
    assert_eq!(fs::read_to_string(&marker).unwrap().trim(), tree.canonicalize().unwrap().to_str().unwrap());
    // The helper names nobody in its log, and still works for a member.
    assert!(!helper.serve_log().contains("starts"), "{}", helper.serve_log());
    let member = lab.machine("member", &format!("max_runs = 1\ncluster_peers = 127.0.0.1:{port}"));
    member.join(&helper.text(&["cluster", "code"])).unwrap();
    let _busy = member.busy();
    let out = output_of(member.build(&tree, &["--anywhere", "echo", "ok"]));
    assert!(out.status.success() && text(&out.stderr).contains("runs on"), "{out:?}");
}

/// Passes a connection on to the helper and keeps what the caller sent.
fn recorder(to: u16) -> (u16, Arc<Mutex<Vec<Vec<u8>>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let talks = Arc::new(Mutex::new(Vec::new()));
    let kept = talks.clone();
    std::thread::spawn(move || {
        for from in listener.incoming().flatten() {
            let kept = kept.clone();
            std::thread::spawn(move || {
                let helper = TcpStream::connect(("127.0.0.1", to)).unwrap();
                let (mut back_from, mut back_to) = (helper.try_clone().unwrap(), from.try_clone().unwrap());
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut back_from, &mut back_to);
                    let _ = back_to.shutdown(Shutdown::Both);
                });
                let (mut from, mut helper, mut said, mut buffer) = (from, helper, Vec::new(), [0u8; 4096]);
                while let Ok(n) = from.read(&mut buffer) {
                    if n == 0 || helper.write_all(&buffer[..n]).is_err() {
                        break;
                    }
                    said.extend(&buffer[..n]);
                }
                let _ = helper.shutdown(Shutdown::Both);
                kept.lock().unwrap().push(said);
            });
        }
    });
    (port, talks)
}

#[test]
fn a_talk_that_is_played_again_runs_nothing() {
    let lab = Lab::new("replay");
    let [caller, helper] = lab.cluster([("caller", "max_runs = 1"), ("helper", "")]);
    let _serving = helper.serve();
    let (through, talks) = recorder(helper.port());
    caller.add_config(&format!("cluster_peers = 127.0.0.1:{through}"));
    let tree = lab.tree("tree", &[("a", "")]);
    let marker = lab.dir.join("ran");
    let _busy = caller.busy();
    let script = format!("echo once >> {}", marker.display());
    let out = output_of(caller.build(&tree, &["--anywhere", "sh", "-c", &script]));
    assert!(out.status.success() && text(&out.stderr).contains("runs on"), "{out:?}");
    assert_eq!(fs::read_to_string(&marker).unwrap(), "once\n");
    until("the talk is over", || !talks.lock().unwrap().is_empty());
    // Somebody on the wire recorded all of it and sends it once more.
    let said = talks.lock().unwrap().iter().max_by_key(|t| t.len()).unwrap().clone();
    assert!(said.len() > 200, "a whole talk: {} bytes", said.len());
    let (answer, closed) = talk(helper.port(), &said, Duration::from_secs(10));
    assert!(closed, "the helper goes on with a played talk: {} bytes back", answer.len());
    // The greeting and its half of the handshake, and not one message more.
    assert!(answer.len() < 8 + 2 + 100, "{} bytes back", answer.len());
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(fs::read_to_string(&marker).unwrap(), "once\n");
    assert_eq!(helper.serve_log().matches("starts").count(), 1, "{}", helper.serve_log());
}

// ---- the tree --------------------------------------------------------------------------

fn git(tree: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(tree)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

#[test]
fn the_tree_arrives_as_it_is_now() {
    let lab = Lab::new("tree");
    let ([caller, helper], _running) = pair(&lab);
    let tree = lab.tree(
        "tree",
        &[
            ("src/kept.rs", "kept\n"),
            ("src/changed.rs", "old\n"),
            ("src/deleted.rs", "gone soon\n"),
            ("old name.txt", "renamed\n"),
            ("run.sh", "#!/bin/sh\necho ran\n"),
            (".gitignore", "ignored/\n*.log\n"),
        ],
    );
    fs::set_permissions(tree.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    symlink("src/kept.rs", tree.join("link")).unwrap();
    git(&tree, &["init", "--quiet"]);
    git(&tree, &["add", "."]);
    git(&tree, &["commit", "--quiet", "-m", "one"]);
    // Files that git ignores stay at home.
    fs::create_dir_all(tree.join("ignored")).unwrap();
    fs::write(tree.join("ignored/big"), "x").unwrap();
    fs::write(tree.join("build.log"), "x").unwrap();
    let look = "find . -path ./.git -prune -o \\( -type f -o -type l \\) -print | LC_ALL=C sort; cat src/changed.rs; ./run.sh; readlink link";
    let run = || {
        let out = output_of(caller.build(&tree, &["--anywhere", "sh", "-c", look]));
        assert!(out.status.success(), "{out:?}");
        (text(&out.stdout), text(&out.stderr))
    };
    let (first, said) = run();
    assert_eq!(first, "./.gitignore\n./link\n./old name.txt\n./run.sh\n./src/changed.rs\n./src/deleted.rs\n./src/kept.rs\nold\nran\nsrc/kept.rs\n");
    assert!(said.contains("sent 6 of 7 files"), "{said}");
    // Nothing of this is committed: a change, a deleted file, a renamed one, a new
    // one, a bit, another link.
    fs::write(tree.join("src/changed.rs"), "new\n").unwrap();
    fs::remove_file(tree.join("src/deleted.rs")).unwrap();
    fs::rename(tree.join("old name.txt"), tree.join("new name.txt")).unwrap();
    fs::write(tree.join("src/added.rs"), "added\n").unwrap();
    fs::remove_file(tree.join("link")).unwrap();
    symlink("run.sh", tree.join("link")).unwrap();
    let (second, said) = run();
    assert_eq!(second, "./.gitignore\n./link\n./new name.txt\n./run.sh\n./src/added.rs\n./src/changed.rs\n./src/kept.rs\nnew\nran\nrun.sh\n");
    assert!(said.contains("sent 3 of 7 files"), "{said}");
    // The same again: nothing to send. And a file without its bit does not run.
    fs::set_permissions(tree.join("run.sh"), fs::Permissions::from_mode(0o644)).unwrap();
    let out = output_of(caller.build(&tree, &["--anywhere", "sh", "-c", "./run.sh"]));
    assert!(!out.status.success() && text(&out.stderr).contains("sent 0 of 7 files"), "{out:?}");
    // One copy for this tree, with a folder for the output of cargo beside it.
    let copies = helper.copies();
    assert_eq!(copies.len(), 1);
    assert!(copies[0].join("target").is_dir() && !copies[0].join("src/ignored").exists());
}

#[test]
fn a_command_arrives_word_for_word() {
    let lab = Lab::new("words");
    let ([caller, _helper], _running) = pair(&lab);
    let tree = lab.tree("tree", &[("a", "")]);
    let odd = [
        "two words",
        "it's",
        "\"quoted\"",
        "$HOME `id` $(id)",
        "semi;colon && | > x",
        "back\\slash",
        "new\nline",
        "ü 漢 🙂",
        "",
        "-flag",
        "*",
    ];
    let show = "for a in \"$@\"; do printf '[%s]' \"$a\"; done";
    let mut args = vec!["--anywhere", "sh", "-c", show, "sh"];
    args.extend(odd);
    let out = output_of(caller.build(&tree, &args));
    assert!(out.status.success() && text(&out.stderr).contains("runs on helper"), "{out:?}");
    assert_eq!(text(&out.stdout), odd.map(|o| format!("[{o}]")).concat());
    assert!(!tree.join("x").exists());
    // Variables: only those of the list travel.
    let mut c = caller.cmd(&["--anywhere", "sh", "-c", "echo \"$RUSTFLAGS|$MY_OWN|$SECRET_TOKEN|$BUILDQ_THREADS\""]);
    c.current_dir(&tree).env("RUSTFLAGS", "-C debuginfo=0").env("MY_OWN", "mine").env("SECRET_TOKEN", "hunter2");
    fs::write(tree.join(".buildq"), "env = MY_OWN, BUILDQ_THREADS\n").unwrap();
    let out = output_of(c.env("BUILDQ_THREADS", "4").stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap());
    assert_eq!(text(&out.stdout), "-C debuginfo=0|mine||\n", "{out:?}");
}

#[test]
fn a_helper_must_fit_the_build() {
    let lab = Lab::new("fits");
    let [caller, plain, gtk] =
        lab.cluster([("caller", "max_runs = 1"), ("plain", ""), ("gtk", "cluster_labels = gtk")]);
    // Each machine has its own tools: one program with two versions.
    let tool = |m: &Machine, version: &str| {
        let bin = m.dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("mytool"), format!("#!/bin/sh\necho mytool {version}\n")).unwrap();
        fs::set_permissions(bin.join("mytool"), fs::Permissions::from_mode(0o755)).unwrap();
        format!("{}:{}", bin.display(), std::env::var("PATH").unwrap())
    };
    let with = |m: Machine, version: &str| {
        let path = tool(&m, version);
        m.set("PATH", &path)
    };
    let (caller, plain, gtk) = (with(caller, "1.0"), with(plain, "2.0"), with(gtk, "1.0"));
    let _serving = (caller.serve(), plain.serve(), gtk.serve());
    caller.knows(&[&plain, &gtk]);
    let tree = lab.tree("tree", &[(".buildq", "anywhere = all\nlabels = gtk\n")]);
    let busy = caller.busy();
    // Only one helper has the label.
    for _ in 0..3 {
        let out = output_of(caller.build(&tree, &["echo", "hi"]));
        assert!(out.status.success() && text(&out.stderr).contains("runs on gtk"), "{out:?}");
    }
    // Without the label both could take it, but one has another version of the tool.
    fs::write(tree.join(".buildq"), "anywhere = all\n").unwrap();
    for _ in 0..4 {
        let out = output_of(caller.build(&tree, &["mytool"]));
        let said = text(&out.stderr);
        assert!(out.status.success() && said.contains("runs on gtk") && text(&out.stdout) == "mytool 1.0\n", "{out:?}");
        assert!(
            !said.contains("plain") || said.contains("plain does not take it (has another mytool: `mytool 2.0`"),
            "{said}"
        );
    }
    // Another system than any of them.
    fs::write(tree.join(".buildq"), "anywhere = all\nsystems = plan9/mips\n").unwrap();
    let build = caller.build(&tree, &["echo", "hi"]);
    std::thread::sleep(Duration::from_secs(4));
    drop(busy);
    let out = output_of(build);
    assert!(out.status.success() && !text(&out.stderr).contains("runs on"), "{out:?}");
}

// ---- faults ----------------------------------------------------------------------------

/// The process that a remote build wrote into this file.
fn pid_in(file: &Path) -> i32 {
    until("the build runs there", || fs::read_to_string(file).is_ok_and(|t| t.ends_with('\n')));
    fs::read_to_string(file).unwrap().trim().parse().unwrap()
}

#[test]
fn ctrl_c_and_a_killed_caller_end_the_build_on_the_helper() {
    let lab = Lab::new("ends");
    let ([caller, helper], _running) = pair(&lab);
    let tree = lab.tree("tree", &[("a", "")]);
    let pid_file = lab.dir.join("pid");
    let script = format!("echo $$ > {}; exec sleep 600", pid_file.display());
    // An interrupt, as `kill -INT` sends it to buildq.
    let mut build = caller.build(&tree, &["--anywhere", "sh", "-c", &script]);
    let there = pid_in(&pid_file);
    assert!(alive(there));
    signal(build.id(), libc::SIGINT);
    let status = end_of(&mut build);
    assert_eq!(status.signal(), Some(libc::SIGINT), "{status:?}");
    until("the build there ends", || !alive(there));
    until("the helper is free", || helper.text(&["--status"]).contains("running  0"));
    // Both processes of the caller killed in one moment: nobody can say goodbye.
    fs::remove_file(&pid_file).unwrap();
    let mut build = caller.build(&tree, &["--anywhere", "sh", "-c", &script]);
    let there = pid_in(&pid_file);
    let (front, keeper) = (build.id(), keeper(build.id()));
    kill_hard(keeper);
    kill_hard(front);
    let _ = build.wait();
    until("the build there ends", || !alive(there));
    until("the helper is free", || helper.text(&["--status"]).contains("running  0"));
    assert!(helper.serve_log().contains("starts"));
}

#[test]
fn a_helper_that_dies_gives_the_build_back() {
    let lab = Lab::new("back");
    let [caller, helper] = lab.cluster([("caller", "max_runs = 1"), ("helper", "")]);
    let (_a, mut serving) = (caller.serve(), helper.serve());
    caller.knows(&[&helper]);
    let busy = caller.busy();
    let tree = lab.tree("tree", &[("a", "")]);
    let (pid_file, log) = (lab.dir.join("pid"), lab.dir.join("log"));
    // The first run, on the helper, never ends by itself. The second one does.
    let script = format!(
        "echo start >> {log}; echo $$ > {pid}; test \"$(pwd)\" = {tree} || exec sleep 600; echo end >> {log}",
        log = log.display(),
        pid = pid_file.display(),
        tree = tree.canonicalize().unwrap().display()
    );
    let build = caller.build(&tree, &["--anywhere", "sh", "-c", &script]);
    let there = pid_in(&pid_file);
    serving.0.kill().unwrap();
    serving.0.wait().unwrap();
    until("the build on the dead helper ends", || !alive(there));
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(fs::read_to_string(&log).unwrap(), "start\n", "it must wait for a place here");
    drop(busy);
    let out = output_of(build);
    let said = text(&out.stderr);
    assert!(
        out.status.success() && said.contains("helper is lost after") && said.contains("starts again here"),
        "{said}"
    );
    assert_eq!(fs::read_to_string(&log).unwrap(), "start\nstart\nend\n");
}

// ---- many builds -------------------------------------------------------------------------

struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        // xorshift64: the same numbers for the same seed, on each machine.
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// Start `count` builds at random times from a full caller with two helpers.
/// `fault` is called once in the middle. Returns the lines of the common log.
fn many(name: &str, seed: u64, count: usize, fault: impl FnOnce(&Machine, &mut Kill)) -> (Vec<String>, Vec<Output>) {
    let lab = Lab::new(name);
    let [caller, one, two] = lab.cluster([("caller", "max_runs = 1"), ("one", ""), ("two", "")]);
    let (_a, mut b, _c) = (caller.serve(), one.serve(), two.serve());
    caller.knows(&[&one, &two]);
    let tree = lab.tree("tree", &[("a", "")]);
    let log = lab.dir.join("log");
    let mut random = Random(seed);
    let mut builds = Vec::new();
    let mut fault = Some(fault);
    for id in 0..count {
        // Each line is one write, so the lines of several builds do not mix.
        let script = format!(
            "echo \"start {id} $(pwd)\" >> {log}; sleep 0.{}; echo \"end {id}\" >> {log}",
            random.below(6),
            log = log.display()
        );
        builds.push(caller.build(&tree, &["--anywhere", "sh", "-c", &script]));
        std::thread::sleep(Duration::from_millis(random.below(300)));
        if id == count / 2 {
            if let Some(fault) = fault.take() {
                fault(&one, &mut b);
            }
        }
    }
    let outs: Vec<Output> = builds.into_iter().map(output_of).collect();
    let lines = fs::read_to_string(&log).unwrap().lines().map(String::from).collect();
    (lines, outs)
}

#[test]
fn no_build_runs_twice_and_none_is_lost() {
    for seed in [1, 2, 3] {
        let count = 14;
        let (lines, outs) = many(&format!("many-{seed}"), seed, count, |_, _| {});
        for (id, out) in outs.iter().enumerate() {
            assert!(out.status.success(), "seed {seed}, build {id}: {out:?}");
            let of = |word: &str| {
                lines
                    .iter()
                    .filter(|l| l.starts_with(&format!("{word} {id} ")) || **l == format!("{word} {id}"))
                    .count()
            };
            assert_eq!((of("start"), of("end")), (1, 1), "seed {seed}, build {id}: {lines:#?}");
        }
        // The caller has one place, so most of them ran on the helpers, on both.
        let on = |name: &str| {
            lines.iter().filter(|l| l.starts_with("start") && l.contains(&format!("/{name}/copies/"))).count()
        };
        assert!(on("one") + on("two") > 0, "seed {seed}: {lines:#?}");
    }
}

#[test]
fn no_build_is_lost_when_a_helper_dies_in_the_middle() {
    for seed in [11, 12] {
        let count = 10;
        let (lines, outs) = many(&format!("many-fault-{seed}"), seed, count, |_, serving| {
            serving.0.kill().unwrap();
            serving.0.wait().unwrap();
        });
        for (id, out) in outs.iter().enumerate() {
            assert!(out.status.success(), "seed {seed}, build {id}: {out:?}");
            let of = |word: &str| {
                lines
                    .iter()
                    .filter(|l| l.starts_with(&format!("{word} {id} ")) || **l == format!("{word} {id}"))
                    .count()
            };
            // A build that was on the dead helper started twice. Each one has an end,
            // and its caller saw exactly one result.
            assert!(
                of("end") >= 1 && of("start") <= 2 && of("end") <= of("start"),
                "seed {seed}, build {id}: {lines:#?}"
            );
        }
    }
}

// ---- the service --------------------------------------------------------------------------

#[test]
fn the_service_shows_what_it_does_and_then_does_only_that() {
    let lab = Lab::new("service");
    let m = lab.machine("m", "");
    // A stand-in for systemctl: it writes down how it was called. The real one is not touched.
    let (bin, home, calls) = (m.dir.join("bin"), m.dir.join("home"), m.dir.join("calls"));
    fs::create_dir_all(&bin).unwrap();
    fs::write(bin.join("systemctl"), format!("#!/bin/sh\necho \"$@\" >> {}\n", calls.display())).unwrap();
    fs::set_permissions(bin.join("systemctl"), fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let m = m
        .set("PATH", &path)
        .set("HOME", home.to_str().unwrap())
        .set("XDG_CONFIG_HOME", home.join("config").to_str().unwrap());
    let unit = home.join("config/systemd/user/buildq-cluster.service");
    // Only looking: the whole plan, and nothing happens.
    let shown = m.text(&["cluster", "service"]);
    assert!(
        shown.contains(unit.to_str().unwrap())
            && shown.contains("cluster serve")
            && shown.contains("Nothing was changed"),
        "{shown}"
    );
    assert!(!unit.exists() && !calls.exists());
    // Not before the machine is in a cluster.
    assert!(text(&m.run(&["cluster", "service", "--install"]).stderr).contains("in no cluster"));
    assert!(m.run(&["cluster", "new"]).status.success());
    m.text(&["cluster", "service", "--install"]);
    let written = fs::read_to_string(&unit).unwrap();
    assert!(shown.contains(written.lines().nth(5).unwrap()), "the file is the one that was shown: {written}");
    assert!(written.contains(&format!("Environment=\"PATH={path}\"")), "{written}");
    assert_eq!(
        fs::read_to_string(&calls).unwrap(),
        "--user daemon-reload\n--user enable --now buildq-cluster.service\n"
    );
    m.text(&["cluster", "service", "--remove"]);
    assert!(
        !unit.exists()
            && fs::read_to_string(&calls)
                .unwrap()
                .ends_with("--user disable --now buildq-cluster.service\n--user daemon-reload\n")
    );
    assert!(!m.run(&["cluster", "service", "--now"]).status.success());
}

// ---- off ---------------------------------------------------------------------------------

/// Threads and sockets of a process.
fn threads_and_sockets(pid: u32) -> (usize, usize) {
    let threads = fs::read_dir(format!("/proc/{pid}/task")).unwrap().count();
    let sockets = fs::read_dir(format!("/proc/{pid}/fd")).unwrap().flatten();
    let sockets =
        sockets.filter(|f| fs::read_link(f.path()).is_ok_and(|to| to.to_string_lossy().starts_with("socket:")));
    (threads, sockets.count())
}

#[test]
fn without_a_cluster_nothing_is_different() {
    let lab = Lab::new("off");
    let alone = lab.machine("alone", "max_runs = 1");
    let tree = lab.tree("tree", &[(".buildq", "anywhere = all\nresults = out\n")]);
    let _busy = alone.busy();
    // The same waiting build, as it always was and with every wish for a cluster.
    let look = |tree: &Path, args: &[&str]| {
        let build = Kill(alone.build(tree, args));
        until("it waits", || alone.text(&["--status"]).contains("waiting  1"));
        std::thread::sleep(Duration::from_millis(300));
        let seen = (threads_and_sockets(build.0.id()), threads_and_sockets(keeper(build.0.id())));
        drop(build);
        until("it is gone", || alone.text(&["--status"]).contains("waiting  0"));
        seen
    };
    let before = look(&tree, &["true"]);
    assert_eq!(look(&tree, &["--anywhere", "--result", "out", "true"]), before, "no thread and no socket more");
    assert!(!alone.dir.join("state/cluster").exists() && !alone.dir.join("copies").exists());
    assert!(!alone.text(&["--status"]).lines().any(|l| l.starts_with("cluster")));
    // In a cluster, a waiting build that may go has one thread more, which asks.
    assert!(alone.run(&["cluster", "new"]).status.success());
    assert_eq!(look(&alone.dir, &["true"]), before, "a build that nobody allowed to go");
    let asking = look(&tree, &["true"]);
    assert_eq!((asking.0, asking.1 .0), (before.0, before.1 .0 + 1), "{asking:?}");
}

// ---- a measurement -------------------------------------------------------------------------

/// `cargo test --test cluster -- --ignored --nocapture a_tree_of_5000_files`
#[test]
#[ignore = "a measurement, not a check"]
fn a_tree_of_5000_files() {
    let lab = Lab::new("measure");
    let ([caller, _helper], _running) = pair(&lab);
    let tree = lab.tree("tree", &[]);
    let mut bytes = 0;
    for i in 0..5000 {
        let dir = tree.join(format!("crate{}/src/m{}", i % 20, i % 7));
        fs::create_dir_all(&dir).unwrap();
        // Sizes like source files: 1 to 20 kB.
        let line = format!("pub fn function_{i}() -> usize {{ {i} }} // some text that is the same in each line\n");
        let text = line.repeat(10 + i % 190);
        bytes += text.len();
        fs::write(dir.join(format!("file{i}.rs")), text).unwrap();
    }
    git(&tree, &["init", "--quiet"]);
    git(&tree, &["add", "."]);
    git(&tree, &["commit", "--quiet", "-m", "one"]);
    let run = |what: &str| {
        let begin = Instant::now();
        let out = output_of(caller.build(&tree, &["--anywhere", "true"]));
        let said = text(&out.stderr);
        assert!(out.status.success() && said.contains("runs on helper"), "{said}");
        let sent = said.lines().find(|l| l.contains("runs on")).unwrap();
        let line = format!("{what}: {:.2} s from start to end of `true`; {sent}\n", begin.elapsed().as_secs_f64());
        std::io::stderr().write_all(line.as_bytes()).unwrap();
    };
    std::io::stderr().write_all(format!("5000 files, {:.1} MB\n", bytes as f64 / 1e6).as_bytes()).unwrap();
    run("first time");
    run("nothing changed");
    fs::write(tree.join("crate3/src/m3/file3.rs"), "pub fn changed() {}\n").unwrap();
    run("one file changed");
}
