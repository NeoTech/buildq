//! A machine that helps: `buildq cluster serve`.
//!
//! It tells the network that it is there, finds the others, and takes a build of
//! another machine when its own queue has room. The build itself is an ordinary
//! `buildq COMMAND` in a copy of the caller's tree, so the queue, the pool and all
//! limits of this machine count for it as for any other build.
//!
//! A guest build lives inside the connection of its caller. When the connection
//! ends, the build ends.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, ToSocketAddrs, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use super::sync::{self, Receive, Roots};
use super::wire::{self, Channel, Fault, Get, Put, Sender};
use super::{guest_key, guests_in_queue, own_name, secret, state_folder, system, Ask, Found, Info, Peer, Run};
use crate::boxed::folder_name;
use crate::config::{Config, Machine};
use crate::run::{self, available_memory};
use crate::say;
use crate::settings::Live;
use crate::snapshot::clean;
use crate::state::{key_hash, Phase, Shared};
use crate::sys::{self, Exit};

/// buildq, started by this file around the build of a guest.
const GUEST: &str = "__buildq-guest";
/// The first bytes of an announcement. After them: the protocol, the TCP port,
/// and a number that lets a machine know its own packets. Nothing else.
const ANNOUNCE: &[u8; 14] = b"buildq-cluster";
const ANNOUNCE_EACH: Duration = Duration::from_secs(5);
/// A machine that is silent for this long is not in the list any more.
const FORGET: Duration = Duration::from_secs(30);
const ASK_EACH: Duration = Duration::from_secs(3);
/// One that is no member is not asked again before this.
const ASK_A_STRANGER_EACH: Duration = Duration::from_secs(60);
/// Connections that have not proved the secret, and all connections.
const MOST_UNPROVED: usize = 32;
const MOST_CONNECTIONS: usize = 128;
const MOST_PEERS: usize = 256;
/// A part of the output of a build in one message.
const OUTPUT: usize = 32 << 10;
/// A build that was told to end gets this long.
const GRACE: Duration = Duration::from_secs(10);

fn held<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the helper looks at before it says yes.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Room {
    /// Guests that have a yes, also those whose build has not started.
    pub guests: usize,
    pub max_guests: usize,
    /// Builds of this machine's owner that wait.
    pub own_waiting: usize,
    /// All builds that run, the guests among them.
    pub running: usize,
    pub guests_running: usize,
    pub max_runs: usize,
    pub paused: bool,
}

/// Is there a place for one more guest? Local work goes first: while a build of
/// this machine waits, the answer is no.
pub fn place(r: &Room) -> Result<(), String> {
    let on_their_way = r.guests.saturating_sub(r.guests_running);
    if r.max_guests == 0 {
        Err("takes no builds of others (cluster_guests = 0)".into())
    } else if r.paused {
        Err("is paused".into())
    } else if r.guests >= r.max_guests {
        Err(format!("has {} guests already", r.guests))
    } else if r.own_waiting > 0 {
        Err("has waiting builds of its own".into())
    } else if r.running + on_their_way >= r.max_runs {
        Err("is full".into())
    } else {
        Ok(())
    }
}

struct Known {
    /// The last announcement. None: from `cluster_peers`, never forgotten.
    heard: Option<Instant>,
    ask_at: Instant,
    fault: String,
    info: Info,
}

struct Hub {
    live: Mutex<Live>,
    secret: [u8; 32],
    id: u64,
    port: u16,
    memory: u64,
    peers: Mutex<HashMap<SocketAddr, Known>>,
    /// The keys of the builds of guests, as the queue knows them.
    guests: Mutex<Vec<u64>>,
    unproved: AtomicUsize,
    connections: AtomicUsize,
    /// A new machine was heard: it shall not wait for our next announcement.
    announce_now: AtomicBool,
}

/// Counts something for as long as it lives.
struct Counted<'a>(&'a AtomicUsize);

impl<'a> Counted<'a> {
    fn below(count: &'a AtomicUsize, most: usize) -> Option<Counted<'a>> {
        if count.fetch_add(1, Ordering::SeqCst) < most {
            return Some(Counted(count));
        }
        count.fetch_sub(1, Ordering::SeqCst);
        None
    }
}

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The place of one guest. It is free again when this is dropped.
struct Place<'a> {
    hub: &'a Hub,
    key: u64,
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        let mut guests = held(&self.hub.guests);
        if let Some(i) = guests.iter().position(|k| *k == self.key) {
            guests.swap_remove(i);
        }
    }
}

impl Hub {
    /// The settings of now: a change of the config file counts here as for a build.
    fn cfg(&self) -> Config {
        let mut live = held(&self.live);
        live.look();
        live.cfg.clone()
    }

    fn room(&self, cfg: &Config, guests: &[u64]) -> Room {
        let shared = Shared::look(&cfg.dir);
        let all = shared.as_ref().map(|s| s.others(None)).unwrap_or_default();
        let (guests_running, guests_waiting) = guests_in_queue(shared.as_ref(), guests);
        let count = |phase| all.iter().filter(|(_, r)| r.phase == phase).count();
        Room {
            guests: guests.len(),
            max_guests: cfg.cluster.guests.unwrap_or(cfg.max_runs),
            own_waiting: count(Phase::Waiting).saturating_sub(guests_waiting),
            running: count(Phase::Running),
            guests_running,
            max_runs: cfg.max_runs,
            paused: cfg.paused,
        }
    }

    fn info(&self) -> Info {
        let cfg = self.cfg();
        let room = self.room(&cfg, &held(&self.guests));
        let busy = Shared::look(&cfg.dir).map_or(0, |s| s.tokens_taken(cfg.threads));
        Info {
            id: self.id,
            name: own_name(&cfg),
            system: system(),
            version: env!("CARGO_PKG_VERSION").into(),
            threads: cfg.threads as u64,
            busy: busy as u64,
            runs: room.running as u64,
            max_runs: room.max_runs as u64,
            waiting: room.own_waiting as u64,
            guests: room.guests as u64,
            max_guests: room.max_guests as u64,
            memory: self.memory,
            free: available_memory(&cfg).unwrap_or(0),
            labels: cfg.cluster.labels.clone(),
        }
    }

    /// Take a place for a guest, if there is one. Two that ask at the same time
    /// see each other, because the list is locked for the look and the entry.
    fn take(&self, cfg: &Config, key: u64) -> Result<Place<'_>, String> {
        let mut guests = held(&self.guests);
        place(&self.room(cfg, &guests))?;
        guests.push(key);
        Ok(Place { hub: self, key })
    }

    fn write_list(&self) {
        let cfg = self.cfg();
        let mut peers: Vec<Peer> = held(&self.peers)
            .iter()
            .map(|(address, k)| Peer { address: address.to_string(), fault: k.fault.clone(), info: k.info.clone() })
            .collect();
        peers.sort_by(|a, b| a.address.cmp(&b.address));
        let found = Found { own: self.info(), port: self.port, peers };
        let folder = state_folder(&cfg);
        let new = folder.join("peers.new");
        let written = sys::create_private(&new).and_then(|mut f| f.write_all(found.text().as_bytes()));
        let _ = written.and_then(|()| std::fs::rename(new, folder.join("peers")));
    }
}

// ---- the program ---------------------------------------------------------------

pub fn serve(cfg: &Config) -> Result<Exit, String> {
    let none = "this machine is in no cluster: `buildq cluster new` makes one, `buildq cluster join` enters one";
    let secret = secret(cfg)?.ok_or(none)?;
    let folder = state_folder(cfg);
    let fail = |e: std::io::Error| format!("cannot use {}: {e}", folder.display());
    sys::private_folder(&folder).map_err(fail)?;
    let lock = sys::open_shared(&folder.join("serve.lock")).map_err(fail)?;
    if !sys::try_lock(&lock, 0).map_err(fail)? {
        return Err("`buildq cluster serve` runs already for this user".into());
    }
    let address: IpAddr =
        cfg.cluster.bind.parse().map_err(|_| format!("cluster_bind: `{}` is no address", cfg.cluster.bind))?;
    // The port of the setting if it is free, so that a firewall rule can name it.
    let listener = TcpListener::bind((address, cfg.cluster.port))
        .or_else(|_| TcpListener::bind((address, 0)))
        .map_err(|e| format!("cannot listen on {address}: {e}"))?;
    let port = listener.local_addr().map_err(|e| format!("listen: {e}"))?.port();
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
    let hub = Arc::new(Hub {
        live: Mutex::new(Live::new(cfg.clone(), None)),
        secret,
        id: now ^ u64::from(std::process::id()) << 40,
        port,
        memory: Machine::here().memory,
        peers: Mutex::new(HashMap::new()),
        guests: Mutex::new(Vec::new()),
        unproved: AtomicUsize::new(0),
        connections: AtomicUsize::new(0),
        announce_now: AtomicBool::new(false),
    });
    hub.write_list();
    let guests = cfg.cluster.guests.unwrap_or(cfg.max_runs);
    say(&format!(
        "cluster: this machine helps as `{}` on port {port}, with at most {guests} builds of others",
        own_name(cfg)
    ));

    let start = |name: &str, work: Box<dyn FnOnce() + Send>| {
        std::thread::Builder::new().name(name.into()).spawn(work).map(drop).map_err(|e| format!("thread: {e}"))
    };
    match sys::udp_shared(cfg.cluster.port) {
        Ok(socket) => {
            let (h, s) = (hub.clone(), socket.try_clone().map_err(|e| format!("socket: {e}"))?);
            start("announce", Box::new(move || announce(&h, &s)))?;
            let h = hub.clone();
            start("listen", Box::new(move || listen(&h, &socket)))?;
        }
        Err(e) => say(&format!(
            "cluster: cannot use UDP port {}: {e}. The others do not find this machine by themselves; name it in \
             their cluster_peers",
            cfg.cluster.port
        )),
    }
    let h = hub.clone();
    start("ask", Box::new(move || ask_the_others(&h)))?;
    let h = hub.clone();
    start("accept", Box::new(move || accept(&h, &listener)))?;

    // This thread only looks if the machine is still a member.
    let mut cleaned: Option<Instant> = None;
    loop {
        if cleaned.is_none_or(|t| t.elapsed() > Duration::from_secs(3600)) {
            cleaned = Some(Instant::now());
            remove_old_copies(&hub.cfg());
        }
        std::thread::sleep(Duration::from_secs(1));
        match super::secret(cfg) {
            Ok(Some(now)) if now == hub.secret => {}
            _ => {
                say("cluster: the secret is gone or another one: this machine helps no more");
                // The builds of guests end with this process.
                drop(lock);
                return Ok(Exit::with(0));
            }
        }
    }
}

fn packet(hub: &Hub) -> Vec<u8> {
    [ANNOUNCE.as_slice(), &[wire::PROTOCOL], &hub.port.to_be_bytes(), &hub.id.to_be_bytes()].concat()
}

/// The addresses of `cluster_peers`. A name without a port has the port of the setting.
fn fixed(cfg: &Config) -> Vec<SocketAddr> {
    let resolve = |peer: &String| {
        let with_port = if peer.contains(':') { peer.clone() } else { format!("{peer}:{}", cfg.cluster.port) };
        with_port.to_socket_addrs().ok()?.find(SocketAddr::is_ipv4)
    };
    cfg.cluster.peers.iter().filter_map(resolve).collect()
}

fn announce(hub: &Hub, socket: &UdpSocket) {
    let _ = socket.set_broadcast(true);
    loop {
        let cfg = hub.cfg();
        let packet = packet(hub);
        if let Ok(all) = cfg.cluster.broadcast.parse::<Ipv4Addr>() {
            let _ = socket.send_to(&packet, (all, cfg.cluster.port));
        }
        // Where a broadcast does not arrive, the machines of the list hear of us this way.
        for peer in fixed(&cfg) {
            let _ = socket.send_to(&packet, (peer.ip(), cfg.cluster.port));
        }
        // At least a second between two, whoever asks.
        std::thread::sleep(Duration::from_secs(1));
        let begin = Instant::now();
        while begin.elapsed() < ANNOUNCE_EACH && !hub.announce_now.swap(false, Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn listen(hub: &Hub, socket: &UdpSocket) {
    let mut buffer = [0u8; 64];
    loop {
        let Ok((n, from)) = socket.recv_from(&mut buffer) else {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        // Exactly our packet, or nothing: a stranger can put anything on this port.
        let Some(([word @ .., protocol, p1, p2], id)) = buffer.get(..n).and_then(|b| b.split_last_chunk::<8>()) else {
            continue;
        };
        if word != ANNOUNCE.as_slice() || *protocol != wire::PROTOCOL || u64::from_be_bytes(*id) == hub.id {
            continue;
        }
        let address = SocketAddr::new(from.ip(), u16::from_be_bytes([*p1, *p2]));
        let mut peers = held(&hub.peers);
        if let Some(known) = peers.get_mut(&address) {
            known.heard = known.heard.map(|_| Instant::now());
        } else if peers.len() < MOST_PEERS && address.is_ipv4() && address.port() != 0 {
            let known = Known {
                heard: Some(Instant::now()),
                ask_at: Instant::now(),
                fault: "found".into(),
                info: Info::default(),
            };
            peers.insert(address, known);
            // It shall not wait for our next announcement.
            hub.announce_now.store(true, Ordering::Relaxed);
        }
    }
}

/// Ask a machine what it is. Only a member can answer.
fn ask(hub: &Hub, address: SocketAddr, name: &str) -> Result<Info, Fault> {
    let mut ch = Channel::connect(address, &hub.secret, Duration::from_secs(2))?;
    let gone = |e: std::io::Error| Fault::Gone(e.to_string());
    ch.send(wire::HELLO, &Put::default().text(env!("CARGO_PKG_VERSION")).text(name).0).map_err(gone)?;
    ch.send(wire::INFO_ASK, &[]).map_err(gone)?;
    match ch.poll(Duration::from_secs(3)).map_err(gone)? {
        Some((wire::INFO, body)) => Info::get(&body).map_err(Fault::Gone),
        _ => Err(Fault::Gone("no answer".into())),
    }
}

fn ask_the_others(hub: &Hub) {
    let mut written = Instant::now();
    // Addresses of the list that turned out to be this machine.
    let mut own: Vec<SocketAddr> = Vec::new();
    loop {
        std::thread::sleep(Duration::from_millis(300));
        let cfg = hub.cfg();
        let now = Instant::now();
        let due: Vec<SocketAddr> = {
            let mut peers = held(&hub.peers);
            for address in fixed(&cfg).into_iter().filter(|a| !own.contains(a)) {
                peers.entry(address).or_insert(Known {
                    heard: None,
                    ask_at: now,
                    fault: "found".into(),
                    info: Info::default(),
                });
            }
            peers.retain(|_, k| k.heard.is_none_or(|t| t.elapsed() < FORGET));
            peers.iter().filter(|(_, k)| k.ask_at <= now).map(|(a, _)| *a).collect()
        };
        let name = own_name(&cfg);
        for address in &due {
            let answer = ask(hub, *address, &name);
            let mut peers = held(&hub.peers);
            match answer {
                // A name in the list that is this machine itself.
                Ok(info) if info.id == hub.id => {
                    own.push(*address);
                    peers.remove(address);
                }
                Ok(info) => {
                    if let Some(k) = peers.get_mut(address) {
                        (k.info, k.fault, k.ask_at) = (info, String::new(), Instant::now() + ASK_EACH);
                    }
                }
                Err(fault) => {
                    if let Some(k) = peers.get_mut(address) {
                        let again = if matches!(fault, Fault::Gone(_)) { ASK_EACH * 2 } else { ASK_A_STRANGER_EACH };
                        (k.fault, k.ask_at) = (fault.text(), Instant::now() + again);
                    }
                }
            }
        }
        if !due.is_empty() || written.elapsed() >= ASK_EACH {
            written = Instant::now();
            hub.write_list();
        }
    }
}

fn accept(hub: &Arc<Hub>, listener: &TcpListener) {
    for stream in listener.incoming() {
        let Ok(stream) = stream else {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        let hub = hub.clone();
        // Too many at once: the stream is dropped here, which closes it.
        let _ = std::thread::Builder::new().name("guest".into()).spawn(move || {
            let Some(_all) = Counted::below(&hub.connections, MOST_CONNECTIONS) else { return };
            let proved = {
                let Some(_unproved) = Counted::below(&hub.unproved, MOST_UNPROVED) else { return };
                Channel::accept(stream, &hub.secret)
            };
            // One without the secret gets no word, and no line in a log that it could fill.
            if let Ok(mut ch) = proved {
                if let Err(e) = member(&hub, &mut ch) {
                    // An answer only for one whose own messages were true: a recorded
                    // handshake that is played again gets nothing.
                    if ch.proved {
                        let _ = ch.send(wire::NO, &Put::default().text(&e).0);
                    }
                }
            }
        });
    }
}

/// The talk with a member: questions about this machine, or one build.
fn member(hub: &Hub, ch: &mut Channel) -> Result<(), String> {
    let hello = ch.expect(wire::HELLO)?;
    let mut hello = Get::new(&hello);
    let (_version, name) = (hello.text()?, hello.text()?);
    loop {
        match ch.recv() {
            Ok((wire::INFO_ASK, _)) => ch.send(wire::INFO, &hub.info().put()).map_err(|e| e.to_string())?,
            Ok((wire::ASK, body)) => return guest(hub, ch, &Ask::get(&body)?, &name),
            Ok((kind, _)) => return Err(format!("a message of kind {kind} where a question was expected")),
            // It has what it wanted.
            Err(_) => return Ok(()),
        }
    }
}

/// The folders of one tree of one caller.
struct TreeCopy {
    folder: PathBuf,
    _lock: sys::LockFile,
}

impl TreeCopy {
    /// The name of the copy for this caller and tree. The two names come from the
    /// other machine: `folder_name` leaves only letters, digits, `-` and `_` of them.
    fn name(ask: &Ask) -> String {
        folder_name(&format!("{}:{}", ask.from, ask.root))
    }

    /// None: another build uses this copy now.
    fn open(cfg: &Config, name: String) -> Result<Option<TreeCopy>, String> {
        let folder = cfg.cluster.dir.join("trees").join(&name);
        let fail = |e: std::io::Error| format!("cannot use {}: {e}", folder.display());
        for dir in [folder.clone(), folder.join("src"), folder.join("target")] {
            sys::private_folder(&dir).map_err(fail)?;
        }
        let lock = sys::open_shared(&folder.join("lock")).map_err(fail)?;
        if !sys::try_lock(&lock, 0).map_err(fail)? {
            return Ok(None);
        }
        // The time of the last use, for the cleaning.
        let _ = std::fs::write(folder.join("used"), "");
        Ok(Some(TreeCopy { folder, _lock: lock }))
    }

    fn roots(&self) -> Roots {
        Roots { tree: self.folder.join("src"), target: Some(self.folder.join("target")) }
    }
}

/// Copies that nobody used for `cluster_keep_days`, and that no build uses now.
fn remove_old_copies(cfg: &Config) {
    let keep = Duration::from_secs(cfg.cluster.keep_days.saturating_mul(86_400));
    let Ok(all) = std::fs::read_dir(cfg.cluster.dir.join("trees")) else { return };
    for folder in all.flatten().map(|e| e.path()) {
        let used = std::fs::metadata(folder.join("used")).and_then(|m| m.modified());
        let old = used.is_ok_and(|t| t.elapsed().is_ok_and(|age| age > keep));
        let free = sys::open_shared(&folder.join("lock")).and_then(|l| sys::try_lock(&l, 0).map(|ok| ok.then_some(l)));
        if let (true, Ok(Some(_lock))) = (old, free) {
            if std::fs::remove_dir_all(&folder).is_ok() {
                say(&format!("cluster: removed the old copy {}", folder.display()));
            }
        }
    }
}

/// Does this machine fit the build? The caller hears the reason.
fn fits(cfg: &Config, ask: &Ask) -> Result<(), String> {
    let own = system();
    if !ask.systems.contains(&own) {
        return Err(format!("is {own}, the build wants {}", clean(&ask.systems.join(" or "))));
    }
    if let Some(label) = ask.labels.iter().find(|l| !cfg.cluster.labels.contains(l)) {
        return Err(format!("does not have the label `{}`", clean(label)));
    }
    if let Some(tool) = ask.tools.iter().find(|t| !super::has_tool(t)) {
        return Err(format!("has no `{}`", clean(tool)));
    }
    let free = available_memory(cfg).unwrap_or(u64::MAX);
    if ask.memory > free {
        return Err(format!("has {} of free memory, the build wants {}", run::gib(free), run::gib(ask.memory)));
    }
    let _ = std::fs::create_dir_all(&cfg.cluster.dir);
    let disk = sys::disk_free(&cfg.cluster.dir).unwrap_or(u64::MAX);
    if disk < cfg.cluster.min_free_disk {
        return Err(format!("has only {} free on its disk", run::gib(disk)));
    }
    Ok(())
}

/// One build of another machine, from the question to the results.
fn guest(hub: &Hub, ch: &mut Channel, ask: &Ask, from: &str) -> Result<(), String> {
    let cfg = hub.cfg();
    fits(&cfg, ask)?;
    // First the place, then the folders: a machine that says no keeps nothing.
    let name = TreeCopy::name(ask);
    let key = guest_key(&name);
    let _place = hub.take(&cfg, key_hash(&key))?;
    let Some(copy) = TreeCopy::open(&cfg, name)? else {
        return Err("has a build in the copy of this tree already".into());
    };
    let io = |e: std::io::Error| format!("the connection ended: {e}");
    ch.send(wire::YES, &[]).map_err(io)?;

    let roots = copy.roots();
    let (index, part) = (copy.folder.join("index"), copy.folder.join("part"));
    Receive { roots: &Roots::plain(&roots.tree), index: &index, only: None, remove: true, part: Some(&part) }
        .run(ch)?;
    // Tools that ask git what is ignored get an answer. The history stays at home.
    if !roots.tree.join(".git").exists() {
        let mut init = Command::new("git");
        init.args(["init", "--quiet"]).arg(&roots.tree).stdin(Stdio::null());
        let _ = init.stdout(Stdio::null()).stderr(Stdio::null()).status();
    }

    let run = Run::get(&ch.expect(wire::RUN)?)?;
    let folder = match run.folder.as_str() {
        "" => roots.tree.clone(),
        inside if sync::valid(inside) => roots.tree.join(inside),
        _ => return Err("refused: the folder of the build is not inside its tree".into()),
    };
    let _ = std::fs::create_dir_all(&folder);
    let env: Vec<&[String]> =
        run.env.as_chunks::<2>().0.iter().filter(|[name, _]| may_travel(name)).map(|pair| pair.as_slice()).collect();
    let env: Vec<String> = env.concat();
    for [tool, wanted] in run.tools.as_chunks::<2>().0 {
        let here = super::version_of(tool, &folder, &env);
        if here != *wanted {
            let (tool, here, wanted) = (clean(tool), clean(&here), clean(wanted));
            return Err(match here.as_str() {
                "" => format!("cannot run `{tool} --version` in this tree (wanted: {wanted})"),
                _ => format!("has another {tool}: `{here}`, the build wants `{wanted}`"),
            });
        }
    }
    let shown = clean(&run.command.join(" "));
    let mut child = start(&run, &key, &folder, &env, &roots).map_err(|e| format!("cannot start buildq: {e}"))?;
    ch.send(wire::STARTED, &[]).map_err(io)?;
    say(&format!("cluster: a build of `{}` starts: {shown}", clean(from)));
    let begin = Instant::now();
    let code = attend(ch, &mut child);
    // Whatever happened: nothing of it runs on.
    let _ = child.kill();
    let _ = child.wait();
    let code = code?;
    say(&format!(
        "cluster: the build of `{}` ended with {code} after {:.0} s: {shown}",
        clean(from),
        begin.elapsed().as_secs_f64()
    ));
    if !run.results.is_empty() {
        let entries = sync::results(&roots, &run.results)?;
        sync::send(ch, &roots, &entries)?;
    }
    ch.send(wire::DONE, &[]).map_err(io)
}

/// A variable of the caller may not change the limits of this machine.
fn may_travel(name: &str) -> bool {
    let plain = |c: char| c.is_ascii_alphanumeric() || c == '_';
    !name.is_empty() && name.chars().all(plain) && !name.starts_with("BUILDQ_") && !name.contains("MAKEFLAGS")
}

/// Start buildq with the command, through a second buildq that ends it when this
/// program is gone.
fn start(run: &Run, key: &str, folder: &Path, env: &[String], roots: &Roots) -> std::io::Result<Child> {
    let mut c = Command::new(std::env::current_exe()?);
    c.arg(GUEST).arg(key).arg("--").args(&run.command).current_dir(folder);
    c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    // This program may itself run inside a build. Its guests do not.
    for name in ["BUILDQ_RUN", "CARGO_MAKEFLAGS", "MAKEFLAGS"] {
        c.env_remove(name);
    }
    for [name, value] in env.as_chunks::<2>().0 {
        c.env(name, value);
    }
    // A guest does not go on to a third machine.
    c.env(super::STAY, "off");
    if let Some(target) = &roots.target {
        c.env("CARGO_TARGET_DIR", target);
    }
    sys::patient(|| c.spawn())
}

/// Send what the build writes, one thread for each of its two streams.
fn forward(stream: u8, mut from: impl Read + Send + 'static, to: Sender, over: Arc<Mutex<bool>>) {
    let _ = std::thread::Builder::new().name("output".into()).spawn(move || {
        let mut buffer = vec![0u8; OUTPUT];
        if let Some(first) = buffer.first_mut() {
            *first = stream;
        }
        loop {
            let n = match from.read(buffer.get_mut(1..).unwrap_or_default()) {
                Ok(0) | Err(_) => return,
                Ok(n) => n,
            };
            // After the exit code nothing more goes out, also when a program that
            // the build left behind still writes.
            let over = held(&over);
            if *over || to.send(wire::OUT, buffer.get(..=n).unwrap_or_default()).is_err() {
                return;
            }
        }
    });
}

/// While the build runs: its output to the caller, the caller's signals to it.
/// The exit code, or an error when the caller is gone.
fn attend(ch: &mut Channel, child: &mut Child) -> Result<i32, String> {
    let over = Arc::new(Mutex::new(false));
    if let Some(out) = child.stdout.take() {
        forward(1, out, ch.sender(), over.clone());
    }
    if let Some(err) = child.stderr.take() {
        forward(2, err, ch.sender(), over.clone());
    }
    let mut orders = child.stdin.take();
    let mut beat = Instant::now();
    let mut gone: Option<(Instant, String)> = None;
    loop {
        if let Some(status) = child.try_wait().map_err(|e| format!("wait: {e}"))? {
            if let Some((_, why)) = gone {
                return Err(why);
            }
            // Give the two threads a moment for the last lines.
            let begin = Instant::now();
            while Arc::strong_count(&over) > 1 && begin.elapsed() < Duration::from_secs(2) {
                std::thread::sleep(Duration::from_millis(5));
            }
            let mut over = held(&over);
            *over = true;
            let code = sys::code_of(status);
            ch.send(wire::EXIT, &Put::default().number(u64::from(code as u32)).0).map_err(|e| e.to_string())?;
            return Ok(code);
        }
        if let Some((since, _)) = &gone {
            if since.elapsed() > GRACE {
                let _ = child.kill();
            }
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }
        let lost = match ch.poll(Duration::from_millis(100)) {
            Ok(Some((wire::SIGNAL, body))) => {
                // The second buildq passes it on to the build.
                let number = Get::new(&body).number().unwrap_or(15).min(255) as u8;
                match orders.as_mut().map(|o| o.write_all(&[number]).and_then(|()| o.flush())) {
                    Some(Ok(())) => None,
                    _ => Some("the build does not listen".to_string()),
                }
            }
            Ok(Some((wire::BEAT_KIND, _))) | Ok(None) => None,
            Ok(Some((kind, _))) => Some(format!("a message of kind {kind} while the build runs")),
            Err(e) => Some(format!("the caller is gone: {e}")),
        };
        let silent = ch.heard.elapsed() > wire::SILENCE;
        if let Some(why) = lost.or_else(|| silent.then(|| "the caller is silent".to_string())) {
            // Closing its input tells the second buildq to end the build.
            orders = None;
            gone = Some((Instant::now(), why));
            continue;
        }
        if beat.elapsed() >= wire::BEAT {
            beat = Instant::now();
            let _ = ch.send(wire::BEAT_KIND, &[]);
        }
    }
}

// ---- the second buildq, around the build of a guest ------------------------------

/// `buildq __buildq-guest KEY -- COMMAND`: run `buildq --key KEY -- COMMAND` and end
/// it when the input closes, which also happens when the serve program is killed.
/// A byte on the input is the number of a signal for the build.
pub fn enter(args: &[OsString]) -> Option<Result<Exit, String>> {
    let (_, rest) = args.split_first().filter(|(a, _)| *a == GUEST)?;
    let [key, _, command @ ..] = rest else {
        return Some(Err("a wrong start of a guest".into()));
    };
    Some((|| {
        let own = std::env::current_exe().map_err(|e| format!("cannot find buildq: {e}"))?;
        let mut c = Command::new(own);
        c.arg("--key").arg(key).arg("--").args(command).stdin(Stdio::null());
        let child = Arc::new(Mutex::new(sys::patient(|| c.spawn()).map_err(|e| format!("cannot start buildq: {e}"))?));
        let pid = held(&child).id();
        let watched = child.clone();
        std::thread::Builder::new()
            .name("orders".into())
            .spawn(move || {
                let mut number = [0u8];
                loop {
                    match std::io::stdin().read(&mut number) {
                        Ok(1) if sys::pass_signal(pid, i32::from(u8::from_le_bytes(number))) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        // buildq ends its build when it is killed: its other half sees to that.
                        _ => {
                            let _ = held(&watched).kill();
                            return;
                        }
                    }
                }
            })
            .map_err(|e| format!("thread: {e}"))?;
        loop {
            if let Some(status) = held(&child).try_wait().map_err(|e| format!("wait: {e}"))? {
                return Ok(Exit::with(sys::code_of(status)));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    })())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn local_work_goes_first() {
        let free = Room { max_guests: 2, max_runs: 3, ..Room::default() };
        assert_eq!(place(&free), Ok(()));
        // One build of the owner waits: no guest, however much room there is.
        assert!(place(&Room { own_waiting: 1, ..free }).unwrap_err().contains("waiting builds of its own"));
        assert!(place(&Room { paused: true, ..free }).unwrap_err().contains("paused"));
        assert!(place(&Room { max_guests: 0, ..free }).is_err());
        // Full: by running builds, and by guests that have a yes and have not started.
        assert!(place(&Room { running: 3, ..free }).unwrap_err().contains("full"));
        assert_eq!(place(&Room { running: 2, ..free }), Ok(()));
        assert!(place(&Room { running: 2, guests: 1, ..free }).is_err());
        assert_eq!(place(&Room { running: 2, guests: 1, guests_running: 1, ..free }), Ok(()));
        assert!(place(&Room { guests: 2, guests_running: 2, running: 2, ..free }).unwrap_err().contains("guests"));
    }

    #[test]
    fn a_variable_of_the_caller_cannot_change_the_limits_here() {
        for ok in ["RUSTFLAGS", "MY_FLAG", "a1"] {
            assert!(may_travel(ok), "{ok}");
        }
        for bad in ["", "BUILDQ_THREADS", "BUILDQ_CONFIG", "CARGO_MAKEFLAGS", "MAKEFLAGS", "A=B", "A B", "é"] {
            assert!(!may_travel(bad), "{bad}");
        }
    }
}
