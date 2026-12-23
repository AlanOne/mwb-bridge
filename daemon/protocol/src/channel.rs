// One encrypted connection to Windows, in whichever version of MWB's stream
// the PC speaks. PowerToys v0.103 replaced v0.102's AES-CBC stream with an
// authenticated one (AuthenticatedStream.cs, #52944) that neither side can
// speak to the other's older version, and two PCs rarely update on the same
// day. Both versions send first, without waiting for us, so the first bytes
// that arrive tell them apart before we've sent anything.
//
// Beyond the encryption, v0.103 changed two things the callers see:
// - Message server: each side sends exactly one Handshake, first, and no
//   HandshakeAck. Any later Handshake or HandshakeAck ends the connection.
// - Clipboard server: a side that's done sending says so with an empty
//   record. It replaces the zero padding after a body, and Windows only
//   keeps a transfer that ended with one.
// See PROTOCOL.md's v0.103 encryption section.

use std::io::{Error, ErrorKind, Read, Result, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use aes_gcm::aead::AeadInOut;
use aes_gcm::{Aes256Gcm, KeyInit};

use crate::mwb_protocol::*;

/// Which end of the TCP connection this machine is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// We connected to Windows.
    Client,
    /// Windows connected to us.
    Server,
}

/// Which of MWB's two servers the connection belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    /// Port 15101: the handshake, input, small clipboard data.
    Messages,
    /// Port 15100: files and big clipboard data.
    Clipboard,
}

/// The start of a v0.103+ hello: a name and the wire version. A v0.102 peer
/// sends a random salt here instead.
const HELLO_START: [u8; 4] = *b"MWB\x01";
const CHALLENGE_SIZE: usize = 32;
const HELLO_SIZE: usize = HELLO_START.len() + 2 + CHALLENGE_SIZE;
const HEADER_SIZE: usize = 2;
const TAG_SIZE: usize = 16;
const MAX_PAYLOAD: usize = 16 * 1024;

/// How long the peer may take over each step of the setup (Windows gives up
/// on the whole of it after 10s).
const SETUP_TIMEOUT: Duration = Duration::from_secs(10);

pub struct Channel {
    wire: Wire,
}

enum Wire {
    /// v0.102: a continuous AES-CBC stream each way.
    Cbc(EncryptedStream),
    /// v0.103+: AES-GCM records.
    Records(Box<Records>),
}

struct Records {
    writer: Aes256Gcm,
    reader: Aes256Gcm,
    send_sequence: u32,
    receive_sequence: u32,
    /// The last record's plaintext, read up to `offset`.
    plain: Vec<u8>,
    offset: usize,
    /// The peer said it's done sending.
    ended: bool,
}

impl Channel {
    /// Sets up encryption on a freshly connected MWB socket, in the version
    /// the peer speaks.
    pub fn open(stream: &mut TcpStream, security_key: &str, role: Role, purpose: Purpose) -> Result<Self> {
        let session_timeout = stream.read_timeout()?;
        stream.set_read_timeout(Some(SETUP_TIMEOUT))?;
        let wire = if peer_speaks_records(stream)? {
            Wire::Records(Box::new(Records::open(stream, security_key, role, purpose)?))
        } else {
            Wire::Cbc(open_encrypted_stream(stream, security_key)?)
        };
        stream.set_read_timeout(session_timeout)?;
        Ok(Self { wire })
    }

    /// Windows' end of the setup, which speaks first, on v0.103+ (`records`)
    /// or v0.102: for tests that play the PC.
    #[doc(hidden)]
    pub fn open_as_windows(stream: &mut TcpStream, security_key: &str, role: Role, purpose: Purpose, records: bool) -> Result<Self> {
        let wire = if records {
            Wire::Records(Box::new(Records::open(stream, security_key, role, purpose)?))
        } else {
            Wire::Cbc(open_encrypted_stream(stream, security_key)?)
        };
        Ok(Self { wire })
    }

    /// Whether setting up the connection already proved that the peer has
    /// the security key and that nothing is replayed (v0.103+). If not, only
    /// its answer to our handshake challenge does.
    pub fn peer_is_proven(&self) -> bool {
        matches!(self.wire, Wire::Records(_))
    }

    /// The PowerToys version this connection's protocol came with.
    pub fn version_name(&self) -> &'static str {
        match self.wire {
            Wire::Cbc(_) => "v0.102",
            Wire::Records(_) => "v0.103+",
        }
    }

    /// Encrypts and sends `data`: on v0.102, whole 16-byte blocks only.
    pub fn send(&mut self, out: &mut impl Write, data: &[u8]) -> Result<()> {
        match &mut self.wire {
            Wire::Cbc(s) => out.write_all(&s.cipher.encrypt(&mut s.write_chain, data)),
            Wire::Records(r) => {
                let mut wire = Vec::with_capacity(data.len() + (data.len() / MAX_PAYLOAD + 1) * (HEADER_SIZE + TAG_SIZE));
                for chunk in data.chunks(MAX_PAYLOAD) {
                    r.seal(chunk, &mut wire)?;
                }
                out.write_all(&wire)
            }
        }
    }

    /// Sends a message-server package, filling in its checksum.
    pub fn send_package(&mut self, out: &mut impl Write, magic_number: u32, package: &mut [u8]) -> Result<()> {
        finalize_send_buf(package, magic_number);
        self.send(out, package)
    }

    /// Sends `packages` in one write, so a whole clipboard transfer doesn't
    /// take thousands of 64-byte ones (a 900KB image is about 19,000
    /// packages).
    pub fn send_packages(&mut self, out: &mut impl Write, magic_number: u32, packages: Vec<[u8; PACKAGE_SIZE_EX]>) -> Result<()> {
        let mut all = Vec::with_capacity(packages.len() * PACKAGE_SIZE_EX);
        for mut package in packages {
            finalize_send_buf(&mut package, magic_number);
            all.extend_from_slice(&package);
        }
        self.send(out, &all)
    }

    /// Reads and decrypts exactly `buf.len()` bytes: on v0.102, whole
    /// 16-byte blocks only.
    pub fn receive(&mut self, stream: &mut impl Read, buf: &mut [u8]) -> Result<()> {
        match &mut self.wire {
            Wire::Cbc(s) => {
                stream.read_exact(buf)?;
                let plain = s.cipher.decrypt(&mut s.read_chain, buf);
                buf.copy_from_slice(&plain);
                Ok(())
            }
            Wire::Records(r) => {
                let mut filled = 0;
                while filled < buf.len() {
                    if r.unread() == 0 && !r.next_record(stream)? {
                        return Err(Error::new(ErrorKind::UnexpectedEof, "the peer finished sending before all of the data came"));
                    }
                    let n = r.unread().min(buf.len() - filled);
                    buf[filled..filled + n].copy_from_slice(&r.plain[r.offset..r.offset + n]);
                    r.offset += n;
                    filled += n;
                }
                Ok(())
            }
        }
    }

    /// Whether decrypted data is waiting here already, which polling the
    /// socket wouldn't show.
    pub fn has_unread(&self) -> bool {
        matches!(&self.wire, Wire::Records(r) if r.unread() > 0)
    }

    /// Whether the next package is already waiting on `stream` and is an
    /// absolute mouse move, so an absolute move just read can be skipped in
    /// favor of it: after a stall, injecting every queued position only
    /// replays the stall. Looks without consuming anything.
    pub fn next_is_absolute_move(&self, stream: &TcpStream, magic_number: u32) -> bool {
        let is_move = |plain: &mut [u8]| validate_and_clean_recv_buf(plain, magic_number) && crate::net::is_absolute_move(plain);
        if self.has_unread() || !crate::net::wait_readable(stream, Duration::ZERO).unwrap_or(false) {
            return false;
        }
        match &self.wire {
            Wire::Cbc(s) => {
                let mut ct = [0u8; PACKAGE_SIZE];
                if !matches!(stream.peek(&mut ct), Ok(PACKAGE_SIZE)) {
                    return false;
                }
                let mut chain = s.read_chain;
                is_move(&mut s.cipher.decrypt(&mut chain, &ct))
            }
            Wire::Records(r) => {
                // Windows sends each package as a record of its own.
                const RECORD: usize = HEADER_SIZE + PACKAGE_SIZE + TAG_SIZE;
                let mut record = [0u8; RECORD];
                if !matches!(stream.peek(&mut record), Ok(RECORD)) || record[..HEADER_SIZE] != (PACKAGE_SIZE as u16).to_be_bytes() {
                    return false;
                }
                let (header, body) = record.split_at_mut(HEADER_SIZE);
                let (plain, tag) = body.split_at_mut(PACKAGE_SIZE);
                unseal(&r.reader, r.receive_sequence, header, plain, tag).is_ok() && is_move(plain)
            }
        }
    }

    /// The clipboard server's handshake: sends `ours`, returns the peer's.
    /// `we_send`: whether the data goes from us to the peer. On v0.103+ the
    /// receiving side then says it has nothing more to send, and the sending
    /// side waits for that.
    pub fn clipboard_handshake(&mut self, stream: &mut TcpStream, ours: &[u8; PACKAGE_SIZE_EX], we_send: bool) -> Result<[u8; PACKAGE_SIZE_EX]> {
        self.send(stream, ours)?;
        let mut theirs = [0u8; PACKAGE_SIZE_EX];
        self.receive(stream, &mut theirs)?;
        if we_send {
            self.expect_end(stream)?;
        } else {
            self.finish_sending(stream)?;
        }
        Ok(theirs)
    }

    /// Sends a `size`-byte body read from `body` and marks its end, the way
    /// the peer's version does. Fails, without the end that makes Windows
    /// keep it, if `body` runs out early.
    pub fn send_body(&mut self, out: &mut impl Write, body: &mut impl Read, size: usize) -> Result<()> {
        if let Wire::Cbc(s) = &mut self.wire {
            return write_padded_body(out, &s.cipher, &mut s.write_chain, body, size);
        }
        const CHUNK: usize = 1 << 20;
        let mut buf = vec![0u8; CHUNK.min(size)];
        let mut left = size;
        while left > 0 {
            let n = left.min(buf.len());
            body.read_exact(&mut buf[..n])?;
            self.send(out, &buf[..n])?;
            left -= n;
        }
        self.finish_sending(out)
    }

    /// Reads a body of `size` bytes from Windows and writes it to `out`,
    /// making sure it's complete.
    pub fn receive_body(&mut self, stream: &mut TcpStream, size: usize, out: &mut impl Write) -> Result<()> {
        if let Wire::Cbc(s) = &mut self.wire {
            return read_pulled_body(stream, &s.cipher, &mut s.read_chain, size, out);
        }
        let mut buf = vec![0u8; MAX_PAYLOAD.min(size)];
        let mut left = size;
        while left > 0 {
            let n = left.min(buf.len());
            self.receive(stream, &mut buf[..n])?;
            out.write_all(&buf[..n])?;
            left -= n;
        }
        self.expect_end(stream)
    }

    /// Tells the peer nothing more is coming (v0.102 has no such thing).
    fn finish_sending(&mut self, out: &mut impl Write) -> Result<()> {
        let Wire::Records(r) = &mut self.wire else { return Ok(()) };
        let mut wire = Vec::new();
        r.seal(&[], &mut wire)?;
        out.write_all(&wire)
    }

    /// Waits for the peer to say nothing more is coming.
    fn expect_end(&mut self, stream: &mut impl Read) -> Result<()> {
        let Wire::Records(r) = &mut self.wire else { return Ok(()) };
        if r.unread() > 0 || r.next_record(stream)? {
            return Err(Error::new(ErrorKind::InvalidData, "the peer sent more than it announced"));
        }
        Ok(())
    }
}

/// Waits for the peer's first bytes, without consuming them, and tells
/// whether they start a v0.103+ hello.
fn peer_speaks_records(stream: &TcpStream) -> Result<bool> {
    let deadline = Instant::now() + SETUP_TIMEOUT;
    let mut start = [0u8; HELLO_START.len()];
    loop {
        let n = match stream.peek(&mut start) {
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return Err(Error::new(ErrorKind::TimedOut, "the peer didn't start the connection setup"));
            }
            Err(e) => return Err(e),
        };
        if n == 0 {
            return Err(Error::new(ErrorKind::UnexpectedEof, "the peer closed the connection before setting it up"));
        }
        if start[..n] != HELLO_START[..n] {
            return Ok(false);
        }
        if n == start.len() {
            return Ok(true);
        }
        // Part of a hello: the rest is on its way.
        if Instant::now() >= deadline {
            return Err(Error::new(ErrorKind::TimedOut, "the peer stopped during the connection setup"));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn hello(role: Role, purpose: Purpose) -> [u8; HELLO_SIZE] {
    use rand::RngExt;
    let mut hello = [0u8; HELLO_SIZE];
    hello[..HELLO_START.len()].copy_from_slice(&HELLO_START);
    hello[HELLO_START.len()] = (purpose == Purpose::Clipboard) as u8;
    hello[HELLO_START.len() + 1] = (role == Role::Client) as u8;
    rand::rng().fill(&mut hello[HELLO_SIZE - CHALLENGE_SIZE..]);
    hello
}

/// Each direction's cipher, client to server first: both come from the
/// security key and the two hellos, the client's first.
fn directional_ciphers(security_key: &str, client_hello: &[u8], server_hello: &[u8]) -> (Aes256Gcm, Aes256Gcm) {
    let transcript = [client_hello, server_hello].concat();
    let mut keys = [0u8; 64];
    pbkdf2::pbkdf2_hmac::<sha2::Sha512>(security_key.as_bytes(), &transcript, KEY_DERIVATION_ITERATIONS, &mut keys);
    let cipher = |key: &[u8]| Aes256Gcm::new_from_slice(key).expect("a 32-byte key");
    (cipher(&keys[..32]), cipher(&keys[32..]))
}

fn nonce(sequence: u32) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[8..].copy_from_slice(&sequence.to_be_bytes());
    nonce
}

/// Decrypts a record's payload in place.
fn unseal(cipher: &Aes256Gcm, sequence: u32, header: &[u8], payload: &mut [u8], tag: &[u8]) -> Result<()> {
    let tag: [u8; TAG_SIZE] = tag.try_into().expect("a 16-byte tag");
    cipher
        .decrypt_inout_detached(&nonce(sequence).into(), header, payload.into(), &tag.into())
        .map_err(|_| Error::new(ErrorKind::InvalidData, "a record from the peer didn't verify"))
}

fn next(sequence: &mut u32) -> Result<u32> {
    let current = *sequence;
    *sequence = current.checked_add(1).ok_or_else(|| Error::other("the connection has reached its record limit"))?;
    Ok(current)
}

impl Records {
    fn open<S: Read + Write>(stream: &mut S, security_key: &str, role: Role, purpose: Purpose) -> Result<Self> {
        let ours = hello(role, purpose);
        stream.write_all(&ours)?;
        let mut theirs = [0u8; HELLO_SIZE];
        stream.read_exact(&mut theirs)?;
        let start = HELLO_START.len();
        if theirs[..start] != HELLO_START {
            return Err(Error::new(ErrorKind::InvalidData, "the peer speaks an unknown protocol version"));
        }
        if theirs[start] != ours[start] || theirs[start + 1] == ours[start + 1] {
            return Err(Error::new(ErrorKind::InvalidData, "the peer set up a different kind of connection"));
        }
        let mut records = match role {
            Role::Client => {
                let (writer, reader) = directional_ciphers(security_key, &ours, &theirs);
                Self::new(writer, reader)
            }
            Role::Server => {
                let (reader, writer) = directional_ciphers(security_key, &theirs, &ours);
                Self::new(writer, reader)
            }
        };
        // Each side proves it has the key with an empty first record. With a
        // different one, Windows may well have hung up before we read its.
        let mut confirmation = Vec::new();
        records.seal(&[], &mut confirmation)?;
        stream.write_all(&confirmation)?;
        match records.next_record(stream) {
            Ok(false) => {}
            Ok(true) => return Err(Error::new(ErrorKind::InvalidData, "the peer sent data before confirming the key")),
            Err(e) => {
                return Err(Error::new(e.kind(), format!("the security key wasn't confirmed, check that it matches PowerToys' ({e})")));
            }
        }
        // That one only ended the setup.
        records.ended = false;
        Ok(records)
    }

    fn new(writer: Aes256Gcm, reader: Aes256Gcm) -> Self {
        Self { writer, reader, send_sequence: 0, receive_sequence: 0, plain: Vec::new(), offset: 0, ended: false }
    }

    fn unread(&self) -> usize {
        self.plain.len() - self.offset
    }

    /// Appends `payload` to `out` as the next record.
    fn seal(&mut self, payload: &[u8], out: &mut Vec<u8>) -> Result<()> {
        let nonce = nonce(next(&mut self.send_sequence)?);
        let header = (payload.len() as u16).to_be_bytes();
        out.extend_from_slice(&header);
        let start = out.len();
        out.extend_from_slice(payload);
        let tag = self
            .writer
            .encrypt_inout_detached(&nonce.into(), &header, (&mut out[start..]).into())
            .map_err(|_| Error::other("couldn't encrypt a record"))?;
        out.extend_from_slice(&tag);
        Ok(())
    }

    /// Reads the next record into `plain`. False if it's the empty one that
    /// says the peer is done sending.
    fn next_record(&mut self, stream: &mut impl Read) -> Result<bool> {
        if self.ended {
            return Ok(false);
        }
        let mut header = [0u8; HEADER_SIZE];
        stream.read_exact(&mut header)?;
        let len = u16::from_be_bytes(header) as usize;
        if len > MAX_PAYLOAD {
            return Err(Error::new(ErrorKind::InvalidData, format!("a record of {len} bytes is too big")));
        }
        self.offset = 0;
        self.plain.clear();
        let mut body = vec![0u8; len + TAG_SIZE];
        stream.read_exact(&mut body)?;
        let sequence = next(&mut self.receive_sequence)?;
        let (payload, tag) = body.split_at_mut(len);
        unseal(&self.reader, sequence, &header, payload, tag)?;
        body.truncate(len);
        self.plain = body;
        self.ended = len == 0;
        Ok(len > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread::JoinHandle;

    const KEY: &str = "SharedKey0123456";
    const MAGIC: u32 = 0x1234_0000;

    fn tcp_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        (client, listener.accept().unwrap().0)
    }

    /// Runs the PC's end of a connection: `Records` when it's on v0.103+
    /// (it speaks first, like `Channel::open` relies on), else v0.102.
    fn windows<T: Send + 'static>(mut stream: TcpStream, records: bool, role: Role, purpose: Purpose, f: impl FnOnce(&mut TcpStream, &mut Channel) -> T + Send + 'static) -> JoinHandle<T> {
        std::thread::spawn(move || {
            let mut channel = Channel::open_as_windows(&mut stream, KEY, role, purpose, records).unwrap();
            f(&mut stream, &mut channel)
        })
    }

    fn mouse(x: u32, y: u32, flags: u32) -> [u8; PACKAGE_SIZE] {
        let mut p = [0u8; PACKAGE_SIZE];
        p[0] = PACKAGE_TYPE_MOUSE;
        pack_u32_le(&mut p, 16, x);
        pack_u32_le(&mut p, 20, y);
        pack_u32_le(&mut p, 28, flags);
        p
    }

    /// Both ends' bytes as Microsoft's own AuthenticatedStream.cs
    /// (v0.103.3551) sent them.
    #[test]
    fn records_match_powertoys_own() {
        let from_hex = |s: &str| -> Vec<u8> { hex::decode(s).unwrap() };
        let client = from_hex("4d57420100011243bccd2b47a5d5e078fcc956bda57f0ff354c350b18a6c345f14f039e842b10000787d04670f26086e414c2bcb1c4d5849000ee771455b28a8d47062f82b37950b2dea9a5fed2eb177175f88463ba95b8b");
        let server = from_hex("4d57420100003eb33a0f3acdcb82b06e68283cbad5b8fa232b3260f09d16f534106d32653638000027adbedd7a965bbfaa5ba1dbce0104b9000e72036aa52ab25e13b4c10aa8d7cad054fa6b0ead9d35f2792828f7de7637");
        let (client_hello, client_records) = client.split_at(HELLO_SIZE);
        let (server_hello, server_records) = server.split_at(HELLO_SIZE);

        // Our end as the client seals what the client sent, and opens what
        // the server did.
        let (writer, reader) = directional_ciphers(KEY, client_hello, server_hello);
        let mut ours = Records::new(writer, reader);
        let mut sent = Vec::new();
        ours.seal(b"", &mut sent).unwrap();
        ours.seal(b"client says hi", &mut sent).unwrap();
        assert_eq!(sent, client_records);
        let mut stream = server_records;
        assert!(!ours.next_record(&mut stream).unwrap());
        ours.ended = false;
        assert!(ours.next_record(&mut stream).unwrap());
        assert_eq!(ours.plain, b"server says hi");
    }

    #[test]
    fn both_versions_work_in_both_roles() {
        for records in [true, false] {
            for (ours, theirs) in [(Role::Client, Role::Server), (Role::Server, Role::Client)] {
                let (mut mac, pc) = tcp_pair();
                mac.set_read_timeout(Some(Duration::from_secs(123))).unwrap();
                let pc = windows(pc, records, theirs, Purpose::Messages, |s, c| {
                    let mut got = [0u8; PACKAGE_SIZE_EX];
                    c.receive(s, &mut got).unwrap();
                    c.send(s, &got).unwrap();
                });
                let mut channel = Channel::open(&mut mac, KEY, ours, Purpose::Messages).unwrap();
                assert_eq!(channel.peer_is_proven(), records);
                assert_eq!(mac.read_timeout().unwrap(), Some(Duration::from_secs(123)), "the session's own timeout is back");
                let sent: Vec<u8> = (0..PACKAGE_SIZE_EX as u8).collect();
                channel.send(&mut mac, &sent).unwrap();
                // A package read in halves, as the receive loop does.
                let mut got = [0u8; PACKAGE_SIZE_EX];
                channel.receive(&mut mac, &mut got[..PACKAGE_SIZE]).unwrap();
                assert_eq!(channel.has_unread(), records);
                channel.receive(&mut mac, &mut got[PACKAGE_SIZE..]).unwrap();
                assert!(!channel.has_unread());
                assert_eq!(got[..], sent[..]);
                pc.join().unwrap();
            }
        }
    }

    #[test]
    fn a_wrong_key_is_named_as_the_problem() {
        let (mut mac, mut pc) = tcp_pair();
        let pc = std::thread::spawn(move || Records::open(&mut pc, "AnotherKey", Role::Server, Purpose::Messages).is_err());
        let error = Channel::open(&mut mac, KEY, Role::Client, Purpose::Messages).err().unwrap();
        assert!(error.to_string().contains("security key"), "{error}");
        assert!(pc.join().unwrap());
    }

    #[test]
    fn a_connection_of_another_kind_or_role_is_refused() {
        for (role, purpose) in [(Role::Server, Purpose::Clipboard), (Role::Client, Purpose::Messages)] {
            let (mut mac, mut pc) = tcp_pair();
            let pc = std::thread::spawn(move || {
                let _ = Records::open(&mut pc, KEY, role, purpose);
            });
            assert!(Channel::open(&mut mac, KEY, Role::Client, Purpose::Messages).is_err());
            drop(mac);
            pc.join().unwrap();
        }
    }

    #[test]
    fn a_tampered_or_repeated_record_is_an_error() {
        let (a, b) = directional_ciphers(KEY, &[1; HELLO_SIZE], &[2; HELLO_SIZE]);
        let (c, d) = directional_ciphers(KEY, &[1; HELLO_SIZE], &[2; HELLO_SIZE]);
        let mut sender = Records::new(a, b);
        let mut wire = Vec::new();
        sender.seal(b"hello", &mut wire).unwrap();
        let mut flipped = wire.clone();
        flipped[3] ^= 1;
        assert!(Records::new(d, c).next_record(&mut flipped.as_slice()).is_err());

        let (c, d) = directional_ciphers(KEY, &[1; HELLO_SIZE], &[2; HELLO_SIZE]);
        let mut receiver = Records::new(d, c);
        let twice = [wire.clone(), wire].concat();
        let mut stream = twice.as_slice();
        assert!(receiver.next_record(&mut stream).unwrap());
        assert_eq!(receiver.plain, b"hello");
        assert!(receiver.next_record(&mut stream).is_err());
    }

    /// Bodies both ways, at sizes around the record and package limits.
    #[test]
    fn bodies_arrive_whole_with_their_end() {
        const SIZES: [usize; 6] = [1, 32, 1000, MAX_PAYLOAD, MAX_PAYLOAD + 1, (1 << 20) + 5];
        let data = |size: usize| -> Vec<u8> { (0..size).map(|i| (i % 251) as u8).collect() };
        for records in [true, false] {
            for size in SIZES {
                let hs = build_clipboard_handshake(PACKAGE_TYPE_CLIPBOARD_PUSH, 3, "mac");
                let theirs = build_clipboard_handshake(PACKAGE_TYPE_CLIPBOARD, 7, "windows");
                // To Windows.
                let (mut mac, pc) = tcp_pair();
                let pc = windows(pc, records, Role::Server, Purpose::Clipboard, move |s, c| {
                    assert_eq!(c.clipboard_handshake(s, &theirs, false).unwrap(), hs);
                    let mut got = Vec::new();
                    c.receive_body(s, size, &mut got).unwrap();
                    got
                });
                let mut channel = Channel::open(&mut mac, KEY, Role::Client, Purpose::Clipboard).unwrap();
                assert_eq!(channel.clipboard_handshake(&mut mac, &hs, true).unwrap(), theirs);
                channel.send_body(&mut mac, &mut data(size).as_slice(), size).unwrap();
                mac.shutdown(std::net::Shutdown::Write).unwrap();
                assert!(pc.join().unwrap() == data(size), "{size} bytes to Windows");
                // From Windows.
                let (mut mac, pc) = tcp_pair();
                let pc = windows(pc, records, Role::Server, Purpose::Clipboard, move |s, c| {
                    c.clipboard_handshake(s, &theirs, true).unwrap();
                    c.send_body(s, &mut data(size).as_slice(), size).unwrap();
                });
                let mut channel = Channel::open(&mut mac, KEY, Role::Client, Purpose::Clipboard).unwrap();
                channel.clipboard_handshake(&mut mac, &hs, false).unwrap();
                let mut got = Vec::new();
                // Read before joining: a big body overfills the socket buffers.
                channel.receive_body(&mut mac, size, &mut got).unwrap();
                pc.join().unwrap();
                assert!(got == data(size), "{size} bytes from Windows");
            }
        }
    }

    #[test]
    fn a_body_without_its_end_is_an_error() {
        let (mut mac, pc) = tcp_pair();
        let pc = windows(pc, true, Role::Server, Purpose::Clipboard, |s, c| c.send(s, &[5u8; 100]).unwrap());
        let mut channel = Channel::open(&mut mac, KEY, Role::Client, Purpose::Clipboard).unwrap();
        pc.join().unwrap();
        assert!(channel.receive_body(&mut mac, 100, &mut Vec::new()).is_err());
    }

    #[test]
    fn a_queued_absolute_move_is_seen_without_being_consumed() {
        for records in [true, false] {
            let (mut mac, pc) = tcp_pair();
            let (go, wait) = std::sync::mpsc::channel::<[u8; PACKAGE_SIZE]>();
            let pc = windows(pc, records, Role::Server, Purpose::Messages, move |s, c| {
                for mut package in wait {
                    c.send_package(s, MAGIC, &mut package).unwrap();
                }
            });
            let mut channel = Channel::open(&mut mac, KEY, Role::Client, Purpose::Messages).unwrap();
            // Nothing queued yet.
            assert!(!channel.next_is_absolute_move(&mac, MAGIC));
            // A move, a click and a relative move: only the first counts.
            for (package, expected) in [
                (mouse(100, 200, 0x200), true),
                (mouse(100, 200, 0x201), false),
                (mouse(100_005, (-100_010i32) as u32, 0x200), false),
            ] {
                go.send(package).unwrap();
                assert!(crate::net::wait_readable(&mac, Duration::from_secs(2)).unwrap());
                assert_eq!(channel.next_is_absolute_move(&mac, MAGIC), expected);
                // Still there to read.
                let mut got = [0u8; PACKAGE_SIZE];
                channel.receive(&mut mac, &mut got).unwrap();
                assert!(validate_and_clean_recv_buf(&mut got, MAGIC));
                assert_eq!(got, package);
            }
            drop(go);
            pc.join().unwrap();
        }
    }
}
