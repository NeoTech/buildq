//! The state that all buildq processes of one user share.
//!
//! One small file, `state`, holds a table with one record for each build. Locks
//! on single bytes far behind the table say what is alive: one byte is the
//! mutex, one byte for each record, one byte for each thread of the pool. The
//! kernel drops a lock when its process is gone, however it died, so a dead
//! build can never keep a place or a thread.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::config::MAX_THREADS;
use crate::sys;

pub const SLOTS: usize = 256;
const SEQ_AT: u64 = 8;
const TABLE_AT: u64 = 4096;
const REC: usize = 64;
const MUTEX: i64 = 1 << 20;
const SLOT_LOCKS: i64 = MUTEX + 1000;
const TOKEN_LOCKS: i64 = MUTEX + 10_000;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Phase {
    #[default]
    Free,
    Waiting,
    Running,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Record {
    pub phase: Phase,
    pub first: bool,
    /// Wants one more thread than it has.
    pub hungry: bool,
    /// Gets no new threads, because the pressure is too high.
    pub braked: bool,
    /// The same, because a drive is too hot.
    pub hot: bool,
    /// Threads of the pool that this build has now.
    pub held: u16,
    pub pid: i32,
    /// Size of the pool as this build knows it.
    pub threads: u16,
    /// The config file has a mistake; this build keeps its old values.
    pub faulty: bool,
    /// Runs, but stands still: more builds run than `max_runs`.
    pub frozen: bool,
    /// Place in the order of arrival.
    pub seq: u64,
    /// When the present phase began, in ms since boot.
    pub since: u64,
    /// Hash of the key; 0 for no key.
    pub key: u64,
}

impl Record {
    fn encode(&self) -> [u8; REC] {
        let mut b = [0u8; REC];
        let phase = match self.phase {
            Phase::Free => 0,
            Phase::Waiting => 1,
            Phase::Running => 2,
        };
        let two = |a: bool, b: bool| u8::from(a) | u8::from(b) << 1;
        // Versions before 0.3.0 do not look at the third bit.
        let marks = two(self.first, self.faulty) | u8::from(self.frozen) << 2;
        // Version 0.1.0 knows only one brake, and takes any value but 0 for it.
        let head = [phase, marks, u8::from(self.hungry), two(self.braked, self.hot)];
        let bytes = head
            .into_iter()
            .chain(self.held.to_le_bytes())
            .chain(self.threads.to_le_bytes())
            .chain(self.pid.to_le_bytes())
            .chain([0; 4])
            .chain(self.seq.to_le_bytes())
            .chain(self.since.to_le_bytes())
            .chain(self.key.to_le_bytes());
        b.iter_mut().zip(bytes).for_each(|(b, v)| *b = v);
        b
    }

    fn decode(b: &[u8]) -> Record {
        let byte = |i: usize| b.get(i).copied().unwrap_or(0);
        let long = |at: usize| (0..8).fold(0u64, |v, i| v | u64::from(byte(at + i)) << (8 * i));
        Record {
            phase: match byte(0) {
                1 => Phase::Waiting,
                2 => Phase::Running,
                _ => Phase::Free,
            },
            first: byte(1) & 1 != 0,
            faulty: byte(1) & 2 != 0,
            frozen: byte(1) & 4 != 0,
            threads: long(6) as u16,
            hungry: byte(2) != 0,
            braked: byte(3) & 1 != 0,
            hot: byte(3) & 2 != 0,
            held: long(4) as u16,
            pid: long(8) as i32,
            seq: long(16),
            since: long(24),
            key: long(32),
        }
    }
}

pub fn key_hash(key: &str) -> u64 {
    // FNV-1a. A clash would only make two builds run one after the other.
    let h = key.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    h.max(1)
}

pub struct Shared {
    file: sys::LockFile,
    pub dir: PathBuf,
}

/// The mutex. Freed on drop.
pub struct Guard<'a>(&'a Shared);

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        let _ = sys::unlock(&self.0.file, MUTEX);
        sys::hold_ctrl_z(false);
    }
}

impl Shared {
    pub fn open(dir: &Path) -> Result<Shared, String> {
        let fail = |what: &Path, e: io::Error| format!("cannot use {}: {e}", what.display());
        sys::private_folder(dir).map_err(|e| fail(dir, e))?;
        let path = dir.join("state");
        let file = sys::open_shared(&path).map_err(|e| fail(&path, e))?;
        // Find out now if this file system knows these locks.
        sys::try_lock(&file, MUTEX - 1).and_then(|_| sys::unlock(&file, MUTEX - 1)).map_err(|e| fail(&path, e))?;
        Ok(Shared { file, dir: dir.to_path_buf() })
    }

    /// Only to look: changes nothing. None when nobody has used the folder yet.
    pub fn look(dir: &Path) -> Option<Shared> {
        let file = sys::open_to_look(&dir.join("state")).ok()?;
        Some(Shared { file, dir: dir.to_path_buf() })
    }

    pub fn state_path(&self) -> PathBuf {
        self.dir.join("state")
    }

    pub fn command_path(&self, slot: usize) -> PathBuf {
        self.dir.join(format!("command-{slot}"))
    }

    /// The file has two lines: the command, and the key if there is one.
    pub fn command_and_key(&self, slot: usize) -> (String, String) {
        let text = std::fs::read_to_string(self.command_path(slot)).unwrap_or_default();
        let mut lines = text.lines().map(String::from);
        (lines.next().unwrap_or_default(), lines.next().unwrap_or_default())
    }

    /// Everybody holds the mutex for well under a millisecond. None means that
    /// it stayed taken: its owner was frozen (SIGSTOP). Try again later.
    pub fn lock(&self) -> io::Result<Option<Guard<'_>>> {
        sys::hold_ctrl_z(true);
        for _ in 0..200 {
            match sys::try_lock(&self.file, MUTEX) {
                Ok(true) => return Ok(Some(Guard(self))),
                Ok(false) => std::thread::sleep(Duration::from_millis(1)),
                Err(e) => {
                    sys::hold_ctrl_z(false);
                    return Err(e);
                }
            }
        }
        sys::hold_ctrl_z(false);
        Ok(None)
    }

    /// Get in line. None when all places of the table are taken. `again` is the
    /// record of a build that was in line before and comes back: it has its old
    /// place in the order, and it has waited since then.
    pub fn join(
        &self,
        _held: &Guard,
        first: bool,
        key: u64,
        again: Option<&Record>,
    ) -> io::Result<Option<(usize, Record)>> {
        for slot in 0..SLOTS {
            if !sys::try_lock(&self.file, SLOT_LOCKS + slot as i64)? {
                continue;
            }
            let mut b = [0u8; 8];
            // A new file is shorter than this: then the number is 0.
            let next = match sys::read_at(&self.file, &mut b, SEQ_AT) {
                Ok(8) => u64::from_le_bytes(b),
                _ => 0,
            };
            let seq = again.map_or(next, |r| r.seq);
            if again.is_none() {
                sys::write_all_at(&self.file, &next.wrapping_add(1).to_le_bytes(), SEQ_AT)?;
            }
            let rec = Record {
                phase: Phase::Waiting,
                first,
                key,
                seq,
                pid: std::process::id() as i32,
                since: again.map_or_else(sys::now_ms, |r| r.since),
                ..Record::default()
            };
            self.write(slot, &rec)?;
            return Ok(Some((slot, rec)));
        }
        Ok(None)
    }

    /// Only the owner of a record writes it. The write also wakes all others,
    /// because they watch the file.
    pub fn write(&self, slot: usize, r: &Record) -> io::Result<()> {
        sys::write_all_at(&self.file, &r.encode(), TABLE_AT + (slot * REC) as u64)
    }

    /// Free the place before our process ends, or before the build goes to another
    /// machine.
    pub fn leave(&self, slot: usize) {
        let _ = self.write(slot, &Record::default());
        sys::remove_job_server(&self.dir, slot);
        let _ = std::fs::remove_file(self.command_path(slot));
        // Last: the next owner of this place must not lose its files to the lines above.
        let _ = sys::unlock(&self.file, SLOT_LOCKS + slot as i64);
    }

    /// The records of all living builds except our own.
    pub fn others(&self, me: Option<usize>) -> Vec<(usize, Record)> {
        let mut table = vec![0u8; SLOTS * REC];
        let mut have = 0;
        while let Some(rest) = table.get_mut(have..).filter(|r| !r.is_empty()) {
            match sys::read_at(&self.file, rest, TABLE_AT + have as u64) {
                Ok(0) | Err(_) => break,
                Ok(n) => have += n,
            }
        }
        table
            .as_chunks::<REC>()
            .0
            .iter()
            .map(|b| Record::decode(b))
            .enumerate()
            .filter(|(i, r)| r.phase != Phase::Free && Some(*i) != me)
            .filter(|(i, _)| sys::is_locked(&self.file, SLOT_LOCKS + *i as i64))
            .collect()
    }

    /// Take one thread of the pool, if one is free. `mine` are the ones that we
    /// have: the kernel would grant those again.
    ///
    /// The numbers of the locks are below the size of the pool, so more can
    /// never be taken. After the pool became smaller, some locks above the new
    /// size are still in use. Then a free number below it is not enough: all
    /// locks together must fit into the new size (see DESIGN.md).
    pub fn take_token(&self, threads: usize, mine: &[usize]) -> Option<usize> {
        let t = self.take_number(threads, mine)?;
        let above = mine.iter().any(|m| *m >= threads) || self.any_above(threads);
        if above && self.tokens_taken(threads) + mine.len() + 1 > threads {
            self.drop_token(t);
            return None;
        }
        Some(t)
    }

    /// Does another build have a lock above the size of the pool?
    pub fn any_above(&self, threads: usize) -> bool {
        let at = |t: usize| TOKEN_LOCKS + t as i64;
        threads < MAX_THREADS && sys::any_locked(&self.file, at(threads), at(MAX_THREADS))
    }

    /// Exchange a lock above the size of the pool for a free one below it. The
    /// number of locks stays the same.
    pub fn move_token(&self, threads: usize, mine: &mut [usize]) -> bool {
        let Some(new) = self.take_number(threads, mine) else {
            return false;
        };
        match mine.iter_mut().find(|t| **t >= threads) {
            Some(old) => {
                self.drop_token(*old);
                *old = new;
                true
            }
            None => {
                self.drop_token(new);
                false
            }
        }
    }

    fn take_number(&self, threads: usize, mine: &[usize]) -> Option<usize> {
        (0..threads)
            .filter(|t| !mine.contains(t))
            .find(|t| matches!(sys::try_lock(&self.file, TOKEN_LOCKS + *t as i64), Ok(true)))
    }

    pub fn drop_token(&self, t: usize) {
        let _ = sys::unlock(&self.file, TOKEN_LOCKS + t as i64);
    }

    /// All threads in use, also those above the size of the pool.
    pub fn tokens_taken(&self, threads: usize) -> usize {
        let end = if self.any_above(threads) { MAX_THREADS } else { threads };
        // From the top: a lock that moves down meanwhile (new one first, then the
        // old one goes) is seen at one of its two places at least.
        (0..end).rev().filter(|t| sys::is_locked(&self.file, TOKEN_LOCKS + *t as i64)).count()
    }
}

/// Who may start next, and why the others wait. `None`: this one may start as
/// far as the order goes.
pub fn blocked_by_order(me: &Record, others: &[(usize, Record)], stopped: &dyn Fn(i32) -> bool) -> Option<Blocked> {
    let running = |k: u64| others.iter().find(|(_, r)| r.phase == Phase::Running && r.key == k).map(|(s, _)| *s);
    if me.key != 0 {
        if let Some(s) = running(me.key) {
            return Some(Blocked::Key(s));
        }
    }
    let rank = |r: &Record| (!r.first, r.seq);
    let mut ahead: Vec<_> =
        others.iter().filter(|(_, r)| r.phase == Phase::Waiting && rank(r) < rank(me) && !stopped(r.pid)).collect();
    ahead.sort_by_key(|(_, r)| rank(r));
    if let Some((s, _)) = ahead.iter().find(|(_, r)| me.key != 0 && r.key == me.key) {
        return Some(Blocked::Key(*s));
    }
    // One that waits for its key does not hold up the ones behind it.
    ahead.retain(|(_, r)| r.key == 0 || running(r.key).is_none());
    ahead.first().map(|(s, _)| Blocked::Behind(*s, ahead.len()))
}

/// Does this running build stand above the limit? The ones that started first go
/// on. Each build decides for itself, and all come to the same answer.
pub fn above_limit(me: &Record, others: &[(usize, Record)], max_runs: usize) -> bool {
    let before = |r: &Record| r.phase == Phase::Running && (r.since, r.seq) < (me.since, me.seq);
    others.iter().filter(|(_, r)| before(r)).count() >= max_runs
}

#[derive(Debug, PartialEq)]
pub enum Blocked {
    Key(usize),
    Behind(usize, usize),
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn rec(phase: Phase, seq: u64, first: bool, key: u64) -> Record {
        Record { phase, seq, first, key, pid: seq as i32, ..Record::default() }
    }

    #[test]
    fn records_survive_the_file() {
        let r = Record {
            phase: Phase::Running,
            first: true,
            hungry: true,
            braked: true,
            hot: true,
            held: 513,
            threads: 700,
            faulty: true,
            frozen: true,
            pid: 4_000_000,
            seq: u64::MAX - 1,
            since: 1 << 40,
            key: key_hash("a"),
        };
        assert_eq!(Record::decode(&r.encode()), r);
        for (braked, hot, byte) in [(false, false, 0), (true, false, 1), (false, true, 2)] {
            let r = Record { braked, hot, ..r };
            assert_eq!((r.encode()[3], Record::decode(&r.encode())), (byte, r));
        }
    }

    /// Each `Shared` has the file open for itself, as each process has.
    #[test]
    fn the_pool_changes_its_size_under_two_users() {
        let dir = std::env::temp_dir().join(format!("buildq-resize-{}", std::process::id()));
        let (a, b, look) = (Shared::open(&dir).unwrap(), Shared::open(&dir).unwrap(), Shared::open(&dir).unwrap());
        let total = || look.tokens_taken(8);
        let (mut ta, mut tb) = (Vec::new(), Vec::new());
        // Size 8, full: a has 0 to 3, b has 4 to 7.
        for _ in 0..4 {
            ta.push(a.take_token(8, &ta).unwrap());
        }
        for _ in 0..4 {
            tb.push(b.take_token(8, &tb).unwrap());
        }
        assert_eq!((a.take_token(8, &ta), total()), (None, 8));
        // a knows the new size 4, b does not yet. a gets nothing, also not a
        // number that is free, while more than 4 are in use.
        a.drop_token(ta.pop().unwrap());
        assert_eq!(a.take_token(4, &ta), None);
        // b, with the old size, may take it: 8 at most, never more.
        tb.push(b.take_token(8, &tb).unwrap());
        assert_eq!((b.take_token(8, &tb), total()), (None, 8));
        // Now b knows too, and its steps end one by one: the total only falls.
        let mut last = total();
        while tb.iter().filter(|t| **t >= 4).count() > 1 {
            let i = tb.iter().position(|t| *t >= 4).unwrap();
            b.drop_token(tb.remove(i));
            assert_eq!(b.take_token(4, &tb), None);
            assert!(total() < last);
            last = total();
        }
        // The last one of b above the size cannot move while 0 to 3 are taken.
        assert_eq!(total(), 5);
        assert!(!b.move_token(4, &mut tb));
        a.drop_token(ta.pop().unwrap());
        assert!(b.move_token(4, &mut tb));
        assert!(tb.iter().all(|t| *t < 4));
        assert_eq!((total(), a.take_token(4, &ta), b.take_token(4, &tb)), (4, None, None));
        // Larger again: a at once, b (old size) finds nothing more below 4.
        for _ in 0..4 {
            ta.push(a.take_token(8, &ta).unwrap());
        }
        assert_eq!((total(), a.take_token(8, &ta), b.take_token(4, &tb)), (8, None, None));
        drop((a, b));
        // Another test may start a process now. Until its exec, that one has a
        // copy of all our open files, and so the locks.
        let begin = std::time::Instant::now();
        while total() > 0 && begin.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(total(), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A build that comes back from another machine takes the number that it had.
    /// Nobody else has it: the counter only grows, and the build left its record.
    #[test]
    fn a_build_that_comes_back_has_its_old_place() {
        let dir = std::env::temp_dir().join(format!("buildq-again-{}", std::process::id()));
        let (a, b) = (Shared::open(&dir).unwrap(), Shared::open(&dir).unwrap());
        let join =
            |s: &Shared, again: Option<&Record>| s.join(&s.lock().unwrap().unwrap(), false, 0, again).unwrap().unwrap();
        let (slot_a, first) = join(&a, None);
        let (_, second) = join(&b, None);
        assert_eq!((first.seq, second.seq), (0, 1));
        a.leave(slot_a);
        assert_eq!(blocked_by_order(&second, &b.others(None), &|_| false), None);
        let before = Record { since: first.since.saturating_sub(5000), ..first };
        let (slot_a, back) = join(&a, Some(&before));
        assert_eq!((back.seq, back.since), (0, before.since), "its place, and the time that it has waited");
        // The one that arrived later is behind it again, and the next number is not used twice.
        assert_eq!(blocked_by_order(&second, &b.others(None), &|_| false), Some(Blocked::Behind(slot_a, 1)));
        a.leave(slot_a);
        assert_eq!(join(&a, None).1.seq, 2);
        drop((a, b));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_newest_builds_stand_above_a_smaller_limit() {
        let run = |since, seq| Record { since, ..rec(Phase::Running, seq, false, 0) };
        let all = [(0, run(10, 3)), (1, run(20, 1)), (2, run(20, 2)), (3, rec(Phase::Waiting, 0, true, 0))];
        let above = |limit| {
            let one = |i: usize| {
                let others: Vec<_> = all.iter().copied().filter(|(s, _)| *s != i).collect();
                above_limit(&all.get(i).unwrap().1, &others, limit)
            };
            [one(0), one(1), one(2)]
        };
        assert_eq!(above(3), [false; 3]);
        assert_eq!(above(2), [false, false, true]);
        assert_eq!(above(1), [false, true, true]);
    }

    #[test]
    fn order_first_and_key() {
        use Phase::*;
        let go = |me: Record, o: &[Record]| {
            let o: Vec<_> = o.iter().copied().enumerate().collect();
            blocked_by_order(&me, &o, &|pid| pid == 99)
        };
        let me = rec(Waiting, 5, false, 0);
        assert_eq!(go(me, &[rec(Waiting, 6, false, 0), rec(Running, 1, false, 0)]), None);
        assert_eq!(go(me, &[rec(Waiting, 4, false, 0)]), Some(Blocked::Behind(0, 1)));
        assert_eq!(go(me, &[rec(Waiting, 6, true, 0)]), Some(Blocked::Behind(0, 1)));
        // A stopped one is passed over, and so is one that waits for its key.
        assert_eq!(go(rec(Waiting, 100, false, 0), &[rec(Waiting, 99, false, 0)]), None);
        assert_eq!(go(me, &[rec(Waiting, 4, false, 7), rec(Running, 1, false, 7)]), None);
        // The same key: one at a time, in order, also against `first` of others.
        let keyed = rec(Waiting, 5, false, 7);
        assert_eq!(go(keyed, &[rec(Running, 1, false, 7)]), Some(Blocked::Key(0)));
        assert_eq!(go(keyed, &[rec(Waiting, 3, false, 7)]), Some(Blocked::Key(0)));
        assert_eq!(go(keyed, &[rec(Waiting, 6, false, 7), rec(Running, 1, false, 8)]), None);
    }
}
