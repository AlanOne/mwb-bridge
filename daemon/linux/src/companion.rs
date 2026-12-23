// This machine's link to the Windows companion app, for copied files: any
// number of them, folders and any size, where PowerToys takes one file of up
// to 100 MB (see `mwb_protocol::companion` for the protocol). Copies only:
// drags need a Wayland drag source, which this bridge doesn't have. So it
// connects as "copies", next to the Mac's own connection rather than in
// place of it. Without a companion, files go the PowerToys way.

use std::net::{Shutdown, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use mwb_protocol::big_path::with_port;
use mwb_protocol::clipboard_sync::too_old_to_send;
use mwb_protocol::companion::{self as proto, FrameWriter, Hello, Offer};
use mwb_protocol::companion_files::{self, name_list, next_offer_id};
use mwb_protocol::config::Config;

use crate::clipboard::{ClipboardShared, receive_companion_copy};

/// The Windows end of the bridge's live connection, if there is one.
pub type Peer = Box<dyn Fn() -> Option<SocketAddr> + Send + Sync>;

pub struct Link {
    /// The connection to the companion and its address, while there is one.
    /// Held while writing to it: not for the input loop.
    writer: Mutex<Option<(FrameWriter<TcpStream>, SocketAddr)>>,
    /// Just the address, which the input loop can look at.
    addr: Mutex<Option<SocketAddr>>,
    /// The Windows PC currently connected to (its key and our name).
    config: Arc<Mutex<Config>>,
    transfers: proto::Transfers,
    shared: ClipboardShared,
    /// A copy that couldn't be delivered, for the bridge to send the
    /// PowerToys way instead.
    failed: Mutex<Option<Copy>>,
}

/// A file copy made here, on its way to Windows.
pub struct Copy {
    pub paths: Vec<PathBuf>,
    /// From `ClipboardShared::copied`.
    pub number: u64,
    /// `ClipboardShared::latest_content` when it was sent.
    pub content: u64,
    pub at: SystemTime,
}

/// How often to look whether the bridge is still connected where the
/// companion is.
const LOOK_EVERY: Duration = Duration::from_secs(2);
const RETRY: Duration = Duration::from_secs(5);

impl Link {
    /// Starts keeping a connection to the companion on the PC `peer` names.
    pub fn start(config: Arc<Mutex<Config>>, shared: ClipboardShared, peer: Peer) -> Arc<Self> {
        let link = Arc::new(Self {
            writer: Mutex::new(None),
            addr: Mutex::new(None),
            config,
            transfers: proto::Transfers::default(),
            shared,
            failed: Mutex::new(None),
        });
        let running = link.clone();
        std::thread::spawn(move || running.run(&peer));
        link
    }

    fn run(self: Arc<Self>, peer: &Peer) {
        let companion = || peer().map(|p| with_port(p, proto::COMPANION_PORT));
        let mut last_error = String::new();
        loop {
            let tried = companion();
            if let Some(addr) = tried {
                let result = self.session(addr, &companion);
                self.set_connected(None);
                // A missing companion looks the same every few seconds:
                // logged once, not on every try.
                let error = result.err().map(|e| e.to_string()).unwrap_or_default();
                if !error.is_empty() && error != last_error {
                    println!("[companion] No link to a companion at {addr}: {error}. Copied files go the PowerToys way.");
                }
                last_error = error;
            }
            // Again in a while, or as soon as the bridge connects elsewhere.
            let waiting = Instant::now();
            while waiting.elapsed() < RETRY && (companion().is_none() || companion() == tried) {
                std::thread::sleep(Duration::from_millis(250));
            }
        }
    }

    /// One connection, until it drops (an error) or the bridge isn't
    /// connected to that address any more.
    fn session(self: &Arc<Self>, addr: SocketAddr, companion: &impl Fn() -> Option<SocketAddr>) -> std::io::Result<()> {
        let cfg = self.config.lock().unwrap().clone();
        let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
        let _ = stream.set_nodelay(true);
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        if let Err(e) = mwb_protocol::net::keep_session_alive(&stream) {
            eprintln!("[companion] Couldn't turn on TCP keepalive: {e}");
        }
        // Only for one frame that stops halfway: between frames it waits
        // in `wait_readable`.
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        let read_half = stream.try_clone()?;
        let (mut writer, mut reader) = proto::open(stream, read_half, &cfg.security_key)?;
        writer.write_json(proto::HELLO, &Hello::copies(&cfg.machine_name))?;
        self.set_connected(Some((writer, addr)));
        // A companion that doesn't know "copies" yet hangs up on it, every
        // time: only one that stays is worth a line.
        let mut stayed = false;
        loop {
            let quiet = !mwb_protocol::net::wait_readable(reader.get_ref(), LOOK_EVERY)?;
            let frame = if quiet { None } else { Some(reader.read_frame()) };
            if !stayed {
                if let Some(Err(e)) = frame {
                    return Err(std::io::Error::other(format!("it hung up right away ({e}): an older companion app, or another security key")));
                }
                println!("[companion] Connected to the companion at {addr}, for copied files.");
                stayed = true;
            }
            let Some(frame) = frame else {
                if companion() != Some(addr) {
                    println!("[companion] The bridge is no longer connected to that PC, disconnecting from its companion.");
                    return Ok(());
                }
                continue;
            };
            match frame? {
                (proto::CLIPBOARD_TO_MAC, body) => match serde_json::from_slice::<Offer>(&body) {
                    Ok(offer) => {
                        println!("[companion] Files copied on Windows ({}): {}", offer.id, name_list(&offer));
                        receive_companion_copy(self, offer, &self.shared);
                    }
                    Err(e) => eprintln!("[companion] Unreadable offer: {e}"),
                },
                (proto::CANCEL, body) => match serde_json::from_slice::<proto::Cancel>(&body) {
                    Ok(cancel) => {
                        println!("[companion] Windows cancelled transfer {}.", cancel.id);
                        self.transfers.cancel(cancel.id);
                    }
                    Err(e) => eprintln!("[companion] Unreadable cancel: {e}"),
                },
                (other, _) => println!("[companion] Ignoring frame {other}."),
            }
        }
    }

    fn set_connected(&self, connection: Option<(FrameWriter<TcpStream>, SocketAddr)>) {
        let mut writer = self.writer.lock().unwrap();
        *self.addr.lock().unwrap() = connection.as_ref().map(|(_, addr)| *addr);
        *writer = connection;
    }

    /// Whether the companion on the PC at `peer` is connected: while the
    /// bridge moves to another PC, it can still be the last one's.
    pub fn is_connected_to(&self, peer: SocketAddr) -> bool {
        *self.addr.lock().unwrap() == Some(with_port(peer, proto::COMPANION_PORT))
    }

    /// Sends an offer to the companion at `to`, and no other.
    fn send_offer(&self, offer: &Offer, to: SocketAddr) -> std::io::Result<()> {
        let mut connection = self.writer.lock().unwrap();
        let Some((writer, _)) = connection.as_mut().filter(|(_, addr)| *addr == to) else {
            return Err(std::io::Error::other("no longer connected to that companion"));
        };
        let sent = writer.write_json(proto::CLIPBOARD_TO_WINDOWS, offer);
        if sent.is_err() {
            // Part of it may have gone out, and nothing after that could be
            // read: `session` ends, and connects again.
            let _ = writer.get_ref().shutdown(Shutdown::Both);
            *connection = None;
            *self.addr.lock().unwrap() = None;
        }
        sent
    }

    /// Fetches an offer's files into `dir`. Returns its top-level items.
    pub fn fetch_files(&self, offer: &Offer, dir: &Path) -> std::io::Result<Vec<PathBuf>> {
        let cfg = self.config.lock().unwrap().clone();
        let addr = self.addr.lock().unwrap().ok_or_else(|| std::io::Error::other("not connected to the companion"));
        // Linux tells every name apart that isn't the same to the byte.
        let same_name = |path: &Path| path.to_string_lossy().into_owned();
        companion_files::fetch_files(&self.transfers, addr, &cfg, offer, dir, same_name, |_| {})
    }

    /// Offers files and folders copied here to the companion on the PC at
    /// `peer` and sends them, in the background: walking folders can take a
    /// while. If that fails they come back from `take_failed`.
    pub fn send_copy(self: &Arc<Self>, copy: Copy, peer: SocketAddr) {
        let link = self.clone();
        let to = with_port(peer, proto::COMPANION_PORT);
        let cfg = self.config.lock().unwrap().clone();
        std::thread::spawn(move || {
            let (files, skipped) = proto::expand_offer_paths(&copy.paths);
            for path in &skipped {
                println!("[companion] Not sending {}: it can't be read, is a link to a folder inside one, or is past the first {} files.", path.display(), proto::MAX_OFFER_FILES);
            }
            if files.is_empty() {
                println!("[companion] Nothing to send in that copy (only empty folders?).");
                return;
            }
            if !link.shared.is_latest_copy(copy.number) {
                println!("[companion] Not sending that copy: something newer was copied.");
                return;
            }
            let offer = companion_files::offer_of(next_offer_id(), &files);
            let id = offer.id;
            println!("[companion] Sending copy {id} to Windows: {}", name_list(&offer));
            let sent = link.send_offer(&offer, to).and_then(|()| companion_files::put_files(&link.transfers, Ok(to), &cfg, id, &files));
            match sent {
                Ok(()) => println!("[companion] Sent copy {id}'s {} file(s).", files.len()),
                Err(e) => {
                    eprintln!("[companion] Sending copy {id} failed: {e}");
                    if !proto::is_cancelled(&e) {
                        let mut failed = link.failed.lock().unwrap();
                        // Never over a newer one that failed too.
                        if failed.as_ref().is_none_or(|f| f.number <= copy.number) {
                            *failed = Some(copy);
                        }
                    }
                }
            }
        });
    }

    /// The copy `send_copy` couldn't deliver, if nothing was copied since,
    /// on either machine, and it wasn't made long ago.
    pub fn take_failed(&self) -> Option<Vec<PathBuf>> {
        let failed = self.failed.lock().unwrap().take()?;
        let latest = self.shared.is_latest_copy(failed.number) && self.shared.latest_content() == failed.content;
        (latest && !too_old_to_send(failed.at)).then_some(failed.paths)
    }
}
