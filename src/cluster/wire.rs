//! Messages between two machines: an encrypted connection, and the bytes of each
//! message.
//!
//! The encryption is Noise (the crate `snow`), with the secret of the cluster as a
//! pre-shared key. Nothing here is cryptography of our own: this file only cuts
//! the stream into messages and counts them.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use snow::StatelessTransportState;

/// Changes when one side could not understand the other any more.
pub const PROTOCOL: u8 = 1;
/// The first bytes of each side, in clear: who speaks, and which protocol.
const WORD: &[u8; 7] = b"buildqc";
const NOISE: &str = "Noise_NNpsk0_25519_ChaChaPoly_SHA256";
/// The largest message of Noise, and the tag that it adds.
const LARGEST: usize = 65535;
const TAG: usize = 16;
/// The most bytes of one message of ours, without its kind.
pub const ROOM: usize = LARGEST - TAG - 1;

/// A stranger gets this long to prove the secret.
pub const HANDSHAKE: Duration = Duration::from_secs(5);
/// Each side sends something at least this often while a build runs.
pub const BEAT: Duration = Duration::from_secs(2);
/// Nothing for this long: the other side is gone.
pub const SILENCE: Duration = Duration::from_secs(20);

// The kinds of messages.
pub const HELLO: u8 = 1;
pub const INFO_ASK: u8 = 2;
pub const INFO: u8 = 3;
pub const ASK: u8 = 4;
pub const YES: u8 = 5;
pub const NO: u8 = 6;
pub const MANIFEST: u8 = 7;
pub const MANIFEST_END: u8 = 8;
pub const WANT: u8 = 9;
pub const WANT_END: u8 = 10;
pub const FILE: u8 = 11;
pub const DATA: u8 = 12;
pub const FILE_END: u8 = 13;
pub const SENT: u8 = 14;
pub const SYNCED: u8 = 15;
pub const RUN: u8 = 16;
pub const STARTED: u8 = 17;
pub const OUT: u8 = 18;
pub const BEAT_KIND: u8 = 19;
pub const SIGNAL: u8 = 20;
pub const EXIT: u8 = 21;
pub const DONE: u8 = 22;

/// Why a connection did not come to be.
#[derive(Debug, PartialEq)]
pub enum Fault {
    /// Nobody there, or the network.
    Gone(String),
    /// Something else listens there.
    Stranger,
    /// A buildq with another protocol; its number.
    Protocol(u8),
    /// A buildq of another cluster, or a wrong secret.
    Secret,
}

impl Fault {
    pub fn text(&self) -> String {
        match self {
            Fault::Gone(e) => format!("does not answer ({e})"),
            Fault::Stranger => "is not a buildq".into(),
            Fault::Protocol(theirs) => {
                format!("speaks protocol {theirs} of the cluster, this buildq speaks {PROTOCOL}: update the older one")
            }
            Fault::Secret => "has another secret: it belongs to another cluster".into(),
        }
    }
}

fn gone(e: impl std::fmt::Display) -> Fault {
    Fault::Gone(e.to_string())
}

fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_string())
}

/// The half that sends. Several threads may share it.
struct Tx {
    stream: TcpStream,
    noise: Arc<StatelessTransportState>,
    sent: u64,
}

impl Tx {
    fn send(&mut self, kind: u8, body: &[u8]) -> io::Result<()> {
        if body.len() > ROOM {
            return Err(bad("a message is too long"));
        }
        let mut plain = Vec::with_capacity(body.len() + 1);
        plain.push(kind);
        plain.extend_from_slice(body);
        let mut frame = vec![0u8; 2 + plain.len() + TAG];
        let room = frame.get_mut(2..).ok_or_else(|| bad("frame"))?;
        let n = self.noise.write_message(self.sent, &plain, room).map_err(|e| bad(&e.to_string()))?;
        // The other side counts the same way, so a message that is lost, doubled
        // or out of order fails there.
        self.sent += 1;
        let length = u16::try_from(n).map_err(|_| bad("a message is too long"))?.to_be_bytes();
        frame.truncate(2 + n);
        frame.iter_mut().zip(length).for_each(|(to, from)| *to = from);
        self.stream.write_all(&frame)
    }
}

/// Sends from another thread than the one that reads.
#[derive(Clone)]
pub struct Sender(Arc<Mutex<Tx>>);

impl Sender {
    pub fn send(&self, kind: u8, body: &[u8]) -> io::Result<()> {
        match self.0.lock() {
            Ok(mut tx) => tx.send(kind, body),
            Err(_) => Err(bad("the connection is broken")),
        }
    }
}

/// A connection to a member of the cluster. Both sides have proved the secret.
pub struct Channel {
    tx: Sender,
    stream: TcpStream,
    noise: Arc<StatelessTransportState>,
    got: u64,
    /// Bytes of a message that has not arrived as a whole.
    part: Vec<u8>,
    pub heard: Instant,
    /// A message of the other side has arrived whole and true. Before that, it has
    /// only shown bytes that somebody could have recorded.
    pub proved: bool,
}

/// Read exactly this many bytes, but not after `until`: one that sends a byte
/// now and then cannot hold a place for long.
fn read_by(stream: &mut TcpStream, buffer: &mut [u8], until: Instant) -> io::Result<()> {
    let mut have = 0;
    while let Some(rest) = buffer.get_mut(have..).filter(|r| !r.is_empty()) {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        stream.set_read_timeout(Some(left))?;
        match stream.read(rest) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => have += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Read one clear message of the handshake: two bytes of length, then the bytes.
fn read_clear(stream: &mut TcpStream, until: Instant) -> io::Result<Vec<u8>> {
    let mut length = [0u8; 2];
    read_by(stream, &mut length, until)?;
    let mut message = vec![0u8; usize::from(u16::from_be_bytes(length))];
    read_by(stream, &mut message, until)?;
    Ok(message)
}

fn write_clear(stream: &mut TcpStream, message: &[u8]) -> io::Result<()> {
    let length = u16::try_from(message.len()).map_err(|_| bad("handshake"))?.to_be_bytes();
    stream.write_all(&[&length, message].concat())
}

/// Both sides say who they are before anything else. A different protocol is a
/// clear answer, not a failed handshake that looks like a wrong secret.
fn greet(stream: &mut TcpStream, until: Instant) -> Result<(), Fault> {
    let mut ours = [0u8; 8];
    ours.iter_mut().zip(WORD).for_each(|(to, from)| *to = *from);
    if let Some(last) = ours.last_mut() {
        *last = PROTOCOL;
    }
    stream.write_all(&ours).map_err(gone)?;
    let mut theirs = [0u8; 8];
    read_by(stream, &mut theirs, until).map_err(|e| match e.kind() {
        io::ErrorKind::UnexpectedEof => Fault::Stranger,
        _ => gone(e),
    })?;
    match theirs.split_last() {
        Some((version, word)) if word == WORD && *version == PROTOCOL => Ok(()),
        Some((version, word)) if word == WORD => Err(Fault::Protocol(*version)),
        _ => Err(Fault::Stranger),
    }
}

fn builder(secret: &[u8; 32]) -> Result<snow::Builder<'_>, Fault> {
    let params: snow::params::NoiseParams = NOISE.parse().map_err(gone)?;
    // The greeting is a part of what both sides sign, so nobody between them
    // can change it.
    snow::Builder::new(params).psk(0, secret).and_then(|b| b.prologue(WORD)).map_err(gone)
}

impl Channel {
    /// Open a connection and prove the secret. `limit` is for each step.
    pub fn connect(to: SocketAddr, secret: &[u8; 32], limit: Duration) -> Result<Channel, Fault> {
        let mut stream = TcpStream::connect_timeout(&to, limit).map_err(gone)?;
        stream.set_write_timeout(Some(limit)).map_err(gone)?;
        let until = Instant::now() + limit * 2;
        greet(&mut stream, until)?;
        let mut noise = builder(secret)?.build_initiator().map_err(gone)?;
        let mut buffer = vec![0u8; 1024];
        let n = noise.write_message(&[], &mut buffer).map_err(gone)?;
        write_clear(&mut stream, buffer.get(..n).unwrap_or_default()).map_err(gone)?;
        // One with another secret closes here, without a word.
        let answer = read_clear(&mut stream, until).map_err(|e| match e.kind() {
            io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset => Fault::Secret,
            _ => gone(e),
        })?;
        noise.read_message(&answer, &mut buffer).map_err(|_| Fault::Secret)?;
        Self::ready(stream, noise)
    }

    /// The other side of `connect`. Says nothing to one that does not have the
    /// secret.
    pub fn accept(mut stream: TcpStream, secret: &[u8; 32]) -> Result<Channel, Fault> {
        stream.set_write_timeout(Some(HANDSHAKE)).map_err(gone)?;
        let until = Instant::now() + HANDSHAKE;
        greet(&mut stream, until)?;
        let mut noise = builder(secret)?.build_responder().map_err(gone)?;
        let mut buffer = vec![0u8; 1024];
        let first = read_clear(&mut stream, until).map_err(gone)?;
        noise.read_message(&first, &mut buffer).map_err(|_| Fault::Secret)?;
        let n = noise.write_message(&[], &mut buffer).map_err(gone)?;
        write_clear(&mut stream, buffer.get(..n).unwrap_or_default()).map_err(gone)?;
        Self::ready(stream, noise)
    }

    fn ready(stream: TcpStream, noise: snow::HandshakeState) -> Result<Channel, Fault> {
        let noise = Arc::new(noise.into_stateless_transport_mode().map_err(gone)?);
        let _ = stream.set_nodelay(true);
        stream.set_write_timeout(Some(SILENCE)).map_err(gone)?;
        let tx = Tx { stream: stream.try_clone().map_err(gone)?, noise: noise.clone(), sent: 0 };
        Ok(Channel {
            tx: Sender(Arc::new(Mutex::new(tx))),
            stream,
            noise,
            got: 0,
            part: Vec::new(),
            heard: Instant::now(),
            proved: false,
        })
    }

    pub fn sender(&self) -> Sender {
        self.tx.clone()
    }

    pub fn send(&self, kind: u8, body: &[u8]) -> io::Result<()> {
        self.tx.send(kind, body)
    }

    /// The next message, if a whole one comes within this time. Bytes of a half
    /// one stay for the next call.
    pub fn poll(&mut self, wait: Duration) -> io::Result<Option<(u8, Vec<u8>)>> {
        let until = Instant::now() + wait;
        loop {
            if let Some(message) = self.whole()? {
                self.heard = Instant::now();
                return Ok(Some(message));
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            self.stream.set_read_timeout(Some(left.max(Duration::from_millis(1))))?;
            let mut buffer = [0u8; 16384];
            match self.stream.read(&mut buffer) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => self.part.extend(buffer.iter().take(n)),
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => return Ok(None),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// The next message. An error when the other side is silent for too long.
    pub fn recv(&mut self) -> io::Result<(u8, Vec<u8>)> {
        match self.poll(SILENCE)? {
            Some(message) => Ok(message),
            None => Err(io::Error::new(io::ErrorKind::TimedOut, "no answer")),
        }
    }

    /// The next message, which must be of this kind. A `NO` carries its reason.
    pub fn expect(&mut self, kind: u8) -> Result<Vec<u8>, String> {
        match self.recv() {
            Ok((k, body)) if k == kind => Ok(body),
            Ok((NO, body)) => Err(Get::new(&body).text().unwrap_or_else(|_| "refused".into())),
            Ok((k, _)) => Err(format!("an answer of kind {k} where {kind} was expected")),
            Err(e) => Err(format!("the connection ended: {e}")),
        }
    }

    fn whole(&mut self) -> io::Result<Option<(u8, Vec<u8>)>> {
        let Some((length, rest)) = self.part.split_first_chunk::<2>() else {
            return Ok(None);
        };
        let length = usize::from(u16::from_be_bytes(*length));
        let Some(cipher) = rest.get(..length) else {
            return Ok(None);
        };
        let mut plain = vec![0u8; length];
        let n = self
            .noise
            .read_message(self.got, cipher, &mut plain)
            .map_err(|_| bad("a message that the secret did not make"))?;
        self.got += 1;
        self.proved = true;
        self.part.drain(..2 + length);
        plain.truncate(n);
        match plain.split_first() {
            Some((kind, body)) => Ok(Some((*kind, body.to_vec()))),
            None => Err(bad("an empty message")),
        }
    }
}

// ---- the bytes of a message -----------------------------------------------------

/// Writes the fields of a message.
#[derive(Default)]
pub struct Put(pub Vec<u8>);

impl Put {
    pub fn byte(mut self, v: u8) -> Put {
        self.0.push(v);
        self
    }

    pub fn number(mut self, v: u64) -> Put {
        self.0.extend(v.to_le_bytes());
        self
    }

    pub fn bytes(mut self, v: &[u8]) -> Put {
        self.0.extend((v.len() as u64).to_le_bytes());
        self.0.extend(v);
        self
    }

    pub fn text(self, v: &str) -> Put {
        self.bytes(v.as_bytes())
    }

    pub fn texts<S: AsRef<str>>(self, all: &[S]) -> Put {
        all.iter().fold(self.number(all.len() as u64), |p, t| p.text(t.as_ref()))
    }
}

/// Reads them again. Believes no length: each one is compared with what is left.
pub struct Get<'a>(&'a [u8]);

impl<'a> Get<'a> {
    pub fn new(bytes: &'a [u8]) -> Get<'a> {
        Get(bytes)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let (head, rest) = self.0.split_at_checked(n).ok_or("a message is too short")?;
        self.0 = rest;
        Ok(head)
    }

    pub fn byte(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?.first().copied().unwrap_or_default())
    }

    pub fn number(&mut self) -> Result<u64, String> {
        let bytes: [u8; 8] = self.take(8)?.try_into().map_err(|_| "a message is too short")?;
        Ok(u64::from_le_bytes(bytes))
    }

    pub fn bytes(&mut self) -> Result<&'a [u8], String> {
        let n = usize::try_from(self.number()?).map_err(|_| "a length that cannot be")?;
        self.take(n)
    }

    pub fn text(&mut self) -> Result<String, String> {
        String::from_utf8(self.bytes()?.to_vec()).map_err(|_| "text that is not UTF-8".into())
    }

    pub fn texts(&mut self) -> Result<Vec<String>, String> {
        let n = self.number()?;
        // Each text needs its length at least: a count above that is a lie.
        if n > (self.0.len() / 8) as u64 {
            return Err("a list that is longer than its message".into());
        }
        (0..n).map(|_| self.text()).collect()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn pair(a: [u8; 32], b: [u8; 32]) -> (Result<Channel, Fault>, Result<Channel, Fault>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let to = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || Channel::accept(listener.accept().unwrap().0, &b));
        let client = Channel::connect(to, &a, Duration::from_secs(5));
        (client, server.join().unwrap())
    }

    #[test]
    fn two_with_the_secret_talk() {
        let (client, server) = pair([7; 32], [7; 32]);
        let (client, mut server) = (client.ok().unwrap(), server.ok().unwrap());
        let long = vec![9u8; ROOM];
        client.send(HELLO, b"one").unwrap();
        client.send(DATA, &long).unwrap();
        assert_eq!(server.recv().unwrap(), (HELLO, b"one".to_vec()));
        assert_eq!(server.recv().unwrap(), (DATA, long));
        assert!(client.send(DATA, &vec![0; ROOM + 1]).is_err());
        assert_eq!(server.poll(Duration::from_millis(20)).unwrap(), None);
        drop(client);
        assert!(server.recv().is_err());
    }

    #[test]
    fn another_secret_is_no_member() {
        let (client, server) = pair([7; 32], [8; 32]);
        assert_eq!(client.err(), Some(Fault::Secret));
        assert_eq!(server.err(), Some(Fault::Secret));
    }

    #[test]
    fn another_protocol_says_its_number() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let to = listener.local_addr().unwrap();
        let old = std::thread::spawn(move || {
            let mut s = listener.accept().unwrap().0;
            s.write_all(b"buildqc\x09").unwrap();
            s.read_exact(&mut [0; 8]).unwrap();
        });
        assert_eq!(Channel::connect(to, &[1; 32], Duration::from_secs(5)).err(), Some(Fault::Protocol(9)));
        old.join().unwrap();
    }

    #[test]
    fn a_message_out_of_its_order_ends_the_talk() {
        let (client, server) = pair([7; 32], [7; 32]);
        let (client, mut server) = (client.ok().unwrap(), server.ok().unwrap());
        client.send(HELLO, b"a").unwrap();
        assert!(server.recv().is_ok());
        // The same bytes again, as somebody on the wire could send them.
        let mut tx = client.tx.0.lock().unwrap();
        tx.sent = 0;
        tx.send(HELLO, b"a").unwrap();
        assert!(server.recv().is_err());
    }

    #[test]
    fn fields_and_lies_about_their_length() {
        let put = Put::default().byte(3).number(1 << 40).text("né").texts(&["a", "b"]);
        let mut get = Get::new(&put.0);
        assert_eq!((get.byte(), get.number(), get.text()), (Ok(3), Ok(1 << 40), Ok("né".into())));
        assert_eq!(get.texts(), Ok(vec!["a".to_string(), "b".to_string()]));
        assert!(get.is_empty() && get.byte().is_err());
        // A length far beyond the message, and a count far beyond it.
        let lie = Put::default().number(u64::MAX);
        assert!(Get::new(&lie.0).bytes().is_err());
        assert!(Get::new(&lie.0).texts().is_err());
        assert!(Get::new(&[0xff, 0xfe]).number().is_err());
        assert!(Get::new(&Put::default().bytes(&[0xff]).0).text().is_err());
    }
}
