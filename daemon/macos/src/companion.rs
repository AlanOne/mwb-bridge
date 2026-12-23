// The Mac's side of the link to the Windows companion app (see
// `mwb_protocol::companion` for the protocol and why the companion
// exists). A background thread keeps a control connection to the companion
// on whichever Windows PC the bridge is connected to; the network thread
// sends it Active/Inactive/offers through `Link` and picks up the
// companion's offers of files dragged on Windows. Without a companion,
// drag-and-drop falls back to PowerToys' own single-file mechanism.

use std::collections::HashSet;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use mwb_protocol::clipboard_sync::too_old_to_send;
use mwb_protocol::companion::{self as proto, FrameWriter, Hello, Offer};
use mwb_protocol::config::Config;
use serde::Serialize;

pub struct Link {
    /// The connected companion's control connection, if any.
    writer: Mutex<Option<FrameWriter<TcpStream>>>,
    /// Where the companion listens, for data connections.
    addr: Mutex<Option<SocketAddr>>,
    connected: AtomicBool,
    /// Whether this Mac has control, for a companion that connects while it
    /// does (see `set_active`).
    active: AtomicBool,
    /// Offers of files dragged on Windows, waiting for the network thread.
    offers: Mutex<Vec<Offer>>,
    /// Offers of files copied on Windows, waiting for the network thread.
    /// With the stretch of syncing they came in.
    clipboard_offers: Mutex<Vec<(Option<u64>, Offer)>>,
    /// The file copies on their way, either way (drags aren't in here).
    copies: Mutex<HashSet<u64>>,
    /// The Windows PC currently connected to (its key and our name).
    config: Arc<Mutex<Config>>,
    /// File transfers to and from the companion going on now.
    pub transfers: proto::Transfers,
    /// A file copy that couldn't be delivered (the link dropped), with the
    /// clipboard generation it was copied at: handed back to the network
    /// thread, which sends it the PowerToys way instead.
    failed_copy: Mutex<Option<FailedCopy>>,
}

struct FailedCopy {
    generation: u64,
    at: SystemTime,
    paths: Vec<PathBuf>,
}

/// See `Link::track_copy`.
pub struct TrackedCopy {
    link: Arc<Link>,
    id: u64,
}

impl Drop for TrackedCopy {
    fn drop(&mut self) {
        self.link.copies.lock().unwrap().remove(&self.id);
    }
}

static LINK: OnceLock<Arc<Link>> = OnceLock::new();

/// The process-wide link, once `start` has run.
pub fn link() -> Option<&'static Arc<Link>> {
    LINK.get()
}

/// Starts keeping a connection to the companion on the PC `peer()` names
/// (the Windows end of the bridge's live connection).
pub fn start(config: Arc<Mutex<Config>>, peer: fn() -> Option<SocketAddr>) {
    let link = Arc::new(Link {
        writer: Mutex::new(None),
        addr: Mutex::new(None),
        connected: AtomicBool::new(false),
        active: AtomicBool::new(false),
        offers: Mutex::new(Vec::new()),
        clipboard_offers: Mutex::new(Vec::new()),
        copies: Mutex::new(HashSet::new()),
        config,
        transfers: proto::Transfers::default(),
        failed_copy: Mutex::new(None),
    });
    if LINK.set(link.clone()).is_ok() {
        let watched = link.clone();
        std::thread::spawn(move || watch(watched, peer));
        std::thread::spawn(move || run(link, peer));
    }
}

/// Closes the control connection once the bridge is no longer connected to
/// that companion's PC at that address (it moved to another PC or from Wi-Fi
/// to the cable, or disconnected), which ends
/// the blocked read in `session` so `run` reconnects where it should.
fn watch(link: Arc<Link>, peer: fn() -> Option<SocketAddr>) {
    loop {
        std::thread::sleep(Duration::from_secs(2));
        // The whole address: an IPv6 link-local one is the same on Wi-Fi and
        // on the cable but for its scope, and files should move along.
        let addr = *link.addr.lock().unwrap();
        if link.is_connected() && addr != peer().map(|p| with_port(p, proto::COMPANION_PORT)) {
            println!("[companion] The bridge is no longer connected at the companion's address, disconnecting from it.");
            if let Some(w) = link.writer.lock().unwrap().as_ref() {
                let _ = w.get_ref().shutdown(std::net::Shutdown::Both);
            }
        }
    }
}

fn run(link: Arc<Link>, peer: fn() -> Option<SocketAddr>) {
    let mut last_error = String::new();
    loop {
        let tried = peer().map(|p| with_port(p, proto::COMPANION_PORT));
        if let Some(addr) = tried {
            match link.session(addr) {
                Ok(()) => last_error.clear(),
                Err(e) => {
                    // A missing companion looks the same every few seconds:
                    // log it once, not on every retry.
                    let msg = e.to_string();
                    if msg != last_error {
                        println!("[companion] No companion at {addr}: {msg} (drag-and-drop uses PowerToys' own instead).");
                        last_error = msg;
                    }
                }
            }
            link.connected.store(false, Ordering::SeqCst);
            *link.writer.lock().unwrap() = None;
        }
        // Again in five seconds, or as soon as the bridge has (re)connected
        // to a PC, or moved to another address of it.
        let mut reconnected = false;
        for _ in 0..20 {
            let now = peer().map(|p| with_port(p, proto::COMPANION_PORT));
            if now.is_some() && (reconnected || now != tried) {
                break;
            }
            reconnected |= now.is_none();
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

/// An offer's file names for the log, the first 20 of them.
fn name_list(offer: &Offer) -> String {
    let names: Vec<&str> = offer.files.iter().take(20).map(|f| f.name.as_str()).collect();
    format!("{}{}", names.join(", "), if offer.files.len() > 20 { ", ..." } else { "" })
}

fn with_port(addr: SocketAddr, port: u16) -> SocketAddr {
    let mut addr = addr;
    addr.set_port(port);
    addr
}

impl Link {
    /// One control connection, until it drops or the bridge moves to
    /// another PC.
    fn session(&self, addr: SocketAddr) -> std::io::Result<()> {
        let cfg = self.config.lock().unwrap().clone();
        let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
        let _ = stream.set_nodelay(true);
        // Sends happen on the input thread: never let one hang there. A
        // companion that vanished is noticed by keepalive within ~30s.
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        if let Err(e) = mwb_protocol::net::set_keepalive(&stream, Duration::from_secs(15), Duration::from_secs(5), 3) {
            eprintln!("[companion] Couldn't turn on TCP keepalive: {e}");
        }
        let read_half = stream.try_clone()?;
        // Something that takes the connection but never answers mustn't
        // hold this up for good; after that, silence is normal.
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        let (mut writer, mut reader) = proto::open(stream, read_half, &cfg.security_key)?;
        reader.get_ref().set_read_timeout(None)?;
        writer.write_json(proto::HELLO, &Hello::control(&cfg.machine_name))?;
        *self.addr.lock().unwrap() = Some(addr);
        {
            // Under the lock, see `tell_active`.
            let mut slot = self.writer.lock().unwrap();
            if self.active.load(Ordering::SeqCst) {
                writer.write_frame(proto::ACTIVE, &[])?;
            }
            *slot = Some(writer);
            self.connected.store(true, Ordering::SeqCst);
        }
        println!("[companion] Connected to the companion at {addr}.");
        loop {
            // Blocks until the companion says something; `watch` cuts the
            // connection when the bridge moves to another PC.
            match reader.read_frame() {
                Ok((proto::OFFER_TO_MAC, body)) => match serde_json::from_slice::<Offer>(&body) {
                    Ok(offer) => {
                        println!("[companion] Windows offers drag {}: {}", offer.id, name_list(&offer));
                        self.offers.lock().unwrap().push(offer);
                    }
                    Err(e) => eprintln!("[companion] Unreadable offer: {e}"),
                },
                Ok((proto::CLIPBOARD_TO_MAC, body)) => match serde_json::from_slice::<Offer>(&body) {
                    Ok(offer) => {
                        println!("[companion] Files copied on Windows ({}): {}", offer.id, name_list(&offer));
                        self.clipboard_offers.lock().unwrap().push((crate::clipboard::sync_stretch(), offer));
                    }
                    Err(e) => eprintln!("[companion] Unreadable clipboard offer: {e}"),
                },
                Ok((proto::CANCEL, body)) => match serde_json::from_slice::<proto::Cancel>(&body) {
                    Ok(cancel) => {
                        println!("[companion] Windows cancelled transfer {}.", cancel.id);
                        self.transfers.cancel(cancel.id);
                    }
                    Err(e) => eprintln!("[companion] Unreadable cancel: {e}"),
                },
                Ok((other, _)) => println!("[companion] Ignoring frame {other}."),
                Err(e) => {
                    println!("[companion] Connection to the companion ended: {e}");
                    return Ok(());
                }
            }
        }
    }

    /// Drops the control connection (its session then reconnects), e.g.
    /// after a sleep it is unlikely to have survived.
    pub fn disconnect(&self, why: &str) {
        if let Some(w) = self.writer.lock().unwrap().take() {
            println!("[companion] Dropping the companion connection: {why}.");
            let _ = w.get_ref().shutdown(std::net::Shutdown::Both);
        }
        self.connected.store(false, Ordering::SeqCst);
    }

    /// Control came to this Mac. A companion that connects from now on is
    /// told by its own session, which holds the same lock while it does, so
    /// each companion gets every ACTIVE and INACTIVE, in order.
    pub fn tell_active(&self) {
        let mut writer = self.writer.lock().unwrap();
        self.active.store(true, Ordering::SeqCst);
        self.write_frame(&mut writer, proto::ACTIVE, &[]);
    }

    /// Control left this Mac.
    pub fn tell_inactive(&self, inactive: &proto::Inactive) {
        let json = serde_json::to_vec(inactive).unwrap_or_default();
        let mut writer = self.writer.lock().unwrap();
        self.active.store(false, Ordering::SeqCst);
        self.write_frame(&mut writer, proto::INACTIVE, &json);
    }

    /// The bridge's connection ended, and with it whatever control this Mac
    /// had. PowerToys takes control back without a word then, so no INACTIVE
    /// would follow, and the companion's own connection often lives through
    /// it: if this Mac had control, that one ends too, which the companion
    /// takes for the end of any drag.
    pub fn forget_active(&self) {
        let mut writer = self.writer.lock().unwrap();
        if self.active.swap(false, Ordering::SeqCst)
            && let Some(w) = writer.take()
        {
            println!("[companion] The bridge's connection ended while this Mac had control, reconnecting to the companion too.");
            let _ = w.get_ref().shutdown(std::net::Shutdown::Both);
            self.connected.store(false, Ordering::SeqCst);
        }
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    fn send_frame(&self, frame: u32, payload: &[u8]) -> bool {
        self.write_frame(&mut self.writer.lock().unwrap(), frame, payload)
    }

    fn write_frame(&self, writer: &mut Option<FrameWriter<TcpStream>>, frame: u32, payload: &[u8]) -> bool {
        let Some(w) = writer.as_mut() else { return false };
        match w.write_frame(frame, payload) {
            Ok(()) => true,
            Err(e) => {
                eprintln!("[companion] Sending to the companion failed: {e}");
                let _ = w.get_ref().shutdown(std::net::Shutdown::Both);
                *writer = None;
                self.connected.store(false, Ordering::SeqCst);
                false
            }
        }
    }

    pub fn send<T: Serialize>(&self, frame: u32, message: &T) -> bool {
        match serde_json::to_vec(message) {
            Ok(json) if json.len() as u64 > proto::MAX_FRAME => {
                eprintln!("[companion] Not sending a message of {} bytes: too big.", json.len());
                false
            }
            Ok(json) => self.send_frame(frame, &json),
            Err(_) => false,
        }
    }

    /// Stops every transfer going on (the menu bar's "Cancel Transfer").
    pub fn cancel_all(&self) {
        for id in self.transfers.ids() {
            self.cancel(id);
        }
    }

    /// Stops offer `id`'s transfer, running or not started yet: tells the
    /// companion first, so it takes the closed connection for a cancel,
    /// then cuts it here.
    pub fn cancel(&self, id: u64) {
        println!("[companion] Cancelling transfer {id}.");
        self.send(proto::CANCEL, &proto::Cancel { id });
        self.transfers.cancel(id);
    }

    /// The file copy `offer_files` couldn't deliver, if nothing has been
    /// copied since and it wasn't long ago.
    pub fn take_failed_copy(&self) -> Option<Vec<PathBuf>> {
        let failed = self.failed_copy.lock().unwrap().take()?;
        if failed.generation != crate::clipboard::generation() {
            return None;
        }
        if too_old_to_send(failed.at) {
            let why = "The connection dropped while the files were being sent. Copy them again.";
            crate::notify::copy_problem(&crate::notify::TO_WINDOWS, failed.generation, "Copy to Windows failed", why);
            return None;
        }
        Some(failed.paths)
    }

    /// Offers of files dragged on Windows that arrived since the last call.
    pub fn take_offers(&self) -> Vec<Offer> {
        std::mem::take(&mut *self.offers.lock().unwrap())
    }

    /// Offers of files copied on Windows that arrived since the last call.
    /// Not those from before or during a pause in syncing the clipboard.
    pub fn take_clipboard_offers(&self) -> Vec<Offer> {
        let offers = std::mem::take(&mut *self.clipboard_offers.lock().unwrap());
        let now = crate::clipboard::sync_stretch();
        let (current, old): (Vec<_>, Vec<_>) = offers.into_iter().partition(|(stretch, _)| now.is_some() && *stretch == now);
        for (_, offer) in old {
            println!("[companion] Leaving copy {} on Windows: clipboard sync is paused, or was.", offer.id);
        }
        current.into_iter().map(|(_, offer)| offer).collect()
    }

    /// Marks transfer `id` as a file copy until the result is dropped, for
    /// `cancel_copies`.
    pub fn track_copy(self: &Arc<Self>, id: u64) -> TrackedCopy {
        self.copies.lock().unwrap().insert(id);
        TrackedCopy { link: self.clone(), id }
    }

    /// Stops every file copy on its way, or about to be: clipboard sync was
    /// paused.
    pub fn cancel_copies(&self) {
        let ids: Vec<u64> = self.copies.lock().unwrap().iter().copied().collect();
        for id in ids {
            self.cancel(id);
        }
    }

    /// Offers `files` under a fresh id with `frame` (a drag or a copy) and
    /// sends their bytes in the background. False if the companion isn't
    /// reachable.
    /// `paths` may include folders: they're offered as every file in them,
    /// named by their path from the folder down, so the companion rebuilds
    /// them. Returns false only when the offer couldn't be sent (the caller
    /// then falls back to PowerToys); with nothing sendable in `paths` (only
    /// empty folders, say) there's nothing to do, which counts as handled.
    /// Walking folders can take a while, so it happens on a thread of its
    /// own, not the caller's (the input thread). Returns false only when the
    /// companion isn't connected (the caller then falls back to PowerToys).
    /// A copy that can't be delivered after all (the link drops while the
    /// folders are walked, or sending fails) comes back from
    /// `take_failed_copy`, so it can still go the PowerToys way; a drag's
    /// files are lost then (its drag has already ended).
    pub fn offer_files(self: &Arc<Self>, frame: u32, paths: Vec<PathBuf>, what: &'static str) -> bool {
        if !self.is_connected() {
            return false;
        }
        let link = self.clone();
        let generation = crate::clipboard::generation();
        std::thread::spawn(move || {
            let is_copy = frame == proto::CLIPBOARD_TO_WINDOWS;
            // A copy that doesn't get through goes back for PowerToys.
            let give_back = |paths: Vec<PathBuf>| {
                if is_copy {
                    // Never over a newer copy that failed too (both fail
                    // together when the link dies).
                    let mut slot = link.failed_copy.lock().unwrap();
                    if slot.as_ref().is_none_or(|f| f.generation <= generation) {
                        *slot = Some(FailedCopy { generation, at: SystemTime::now(), paths });
                    }
                }
            };
            let problem = |title: &str, body: &str| {
                if is_copy {
                    crate::notify::copy_problem(&crate::notify::TO_WINDOWS, generation, title, body);
                } else {
                    crate::notify::problem(title, body);
                }
            };
            let title = if is_copy { "Copy to Windows failed" } else { "Drag to Windows failed" };
            let (files, skipped) = proto::expand_offer_paths(&paths);
            for path in &skipped {
                println!("[companion] Not sending {}: it can't be read, is a link to a folder inside one, or is past the first {} files.", path.display(), proto::MAX_OFFER_FILES);
            }
            if files.is_empty() {
                println!("[companion] Nothing to send in that {what} (only empty folders?).");
                problem(title, "There's nothing in it to send: only empty folders, or files that can't be read.");
                return;
            }
            if !skipped.is_empty() {
                let names: Vec<_> = skipped.iter().map(|p| p.file_name().unwrap_or_default().to_string_lossy()).collect();
                problem("Not everything goes to Windows", &format!("Left out (unreadable, links to folders, or too many files): {}", crate::notify::names(&names)));
            }
            let lost = |why: &str| {
                // A copy gets another chance, the PowerToys way.
                if !is_copy {
                    problem(title, why);
                }
            };
            let id = next_offer_id();
            // Tracked first, then checked: a pause right after the check
            // finds it to cancel.
            let _copy = is_copy.then(|| link.track_copy(id));
            if is_copy && generation != crate::clipboard::generation() {
                println!("[companion] Not sending {what} {id}: something newer was copied, or clipboard sync was paused.");
                return;
            }
            let offer = Offer {
                id,
                files: files
                    .iter()
                    .map(|(p, name)| proto::FileInfo { name: name.clone(), size: std::fs::metadata(p).map(|m| m.len()).unwrap_or(0) })
                    .collect(),
            };
            if !link.send(frame, &offer) {
                eprintln!("[companion] Couldn't offer {what} {id}: the companion link dropped.");
                lost("The connection to the companion app dropped.");
                give_back(paths);
                return;
            }
            println!("[companion] Sending {what} {id} to Windows: {}", name_list(&offer));
            match link.put_files(id, &files) {
                Ok(()) => println!("[companion] Sent {what} {id}'s {} file(s).", files.len()),
                Err(e) => {
                    eprintln!("[companion] Sending {what} {id} failed: {e}");
                    if !link.transfers.was_cancelled(id) {
                        lost(&format!("Couldn't send the files: {e}"));
                        give_back(paths);
                    }
                }
            }
        });
        true
    }

    fn data_connection(&self, op: &str, id: u64) -> std::io::Result<(FrameWriter<TcpStream>, proto::FrameReader<TcpStream>)> {
        let addr = self.addr.lock().unwrap().ok_or_else(|| std::io::Error::other("not connected to the companion"))?;
        let cfg = self.config.lock().unwrap().clone();
        data_connection(addr, &cfg, op, id)
    }

    /// Fetches an offer's files into `dir`. Every file is created (empty)
    /// up front and passed to `on_created`, so a drag of them all can start
    /// while the bytes are still arriving.
    /// The files are created (empty) before connecting, so a drag of them
    /// can start while the connection is still being set up.
    /// If fetching fails, the files are deleted again (a drag already using
    /// them is cancelled on release, since its fetch failed).
    /// Returns (and passes to `on_created`) the offer's top-level items:
    /// its files, and the folders files inside folders were rebuilt in.
    pub fn fetch_files(&self, offer: &Offer, dir: &Path, on_created: impl FnMut(&Path)) -> std::io::Result<Vec<PathBuf>> {
        let (files, top) = create_placeholders(offer, dir, on_created)?;
        let total = offer.files.iter().map(|f| f.size).sum();
        let result = match self.transfers.begin(offer.id, false, total) {
            Some(transfer) => {
                let received = self.data_connection("get", offer.id).and_then(|(_writer, mut reader)| {
                    transfer.attach(reader.get_ref());
                    receive_into(&mut reader, files, |n| transfer.add(n))
                });
                transfer.outcome(received)
            }
            None => Err(proto::cancelled_error()),
        };
        if let Err(e) = result {
            for path in &top {
                let _ = if path.is_dir() { std::fs::remove_dir_all(path) } else { std::fs::remove_file(path) };
            }
            let _ = std::fs::remove_dir(dir); // only if empty
            return Err(e);
        }
        Ok(top)
    }

    /// Sends `files` (each with the name it was offered under) as drag
    /// `id`'s bytes.
    pub fn put_files(&self, id: u64, files: &[(PathBuf, String)]) -> std::io::Result<()> {
        let total = files.iter().map(|(p, _)| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)).sum();
        let transfer = self.transfers.begin(id, true, total).ok_or_else(proto::cancelled_error)?;
        let sent = self.data_connection("put", id).and_then(|(mut writer, _reader)| {
            transfer.attach(writer.get_ref());
            proto::send_files(&mut writer, files, |n| transfer.add(n))
        });
        transfer.outcome(sent)
    }
}

/// A fresh offer id: unique even for offers made in the same millisecond
/// (a copy and a drag at once), and above any from an earlier run, which
/// the companion may still have (they're milliseconds since 1970).
fn next_offer_id() -> u64 {
    use std::sync::atomic::AtomicU64;
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
    let mut last = LAST.load(Ordering::SeqCst);
    loop {
        let id = now.max(last + 1);
        match LAST.compare_exchange(last, id, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return id,
            Err(actual) => last = actual,
        }
    }
}

fn data_connection(addr: SocketAddr, cfg: &Config, op: &str, id: u64) -> std::io::Result<(FrameWriter<TcpStream>, proto::FrameReader<TcpStream>)> {
    let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));
    let read_half = stream.try_clone()?;
    let (mut writer, reader) = proto::open(stream, read_half, &cfg.security_key)?;
    writer.write_json(proto::HELLO, &Hello::data(&cfg.machine_name, op, id))?;
    Ok((writer, reader))
}

/// Creates the offer's files, empty, in `dir`, rebuilding folders from
/// their relative names (`folder/sub/a.txt`), each part made safe. Every
/// offered folder keeps one place, and any name that would land on
/// something already there (a file where a folder goes, or a name APFS sees
/// as the same, which by default ignores case) gets " (2)" and so on. Each
/// loose file is a top-level item of its own. Returns every file in offer
/// order, and the top-level items, each passed to `on_created` once
/// everything exists. On failure, everything made in `dir` is removed.
fn create_placeholders(offer: &Offer, dir: &Path, mut on_created: impl FnMut(&Path)) -> std::io::Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    std::fs::create_dir_all(dir)?;
    let laid_out = lay_out(offer, dir).and_then(|(files, top)| {
        for path in &files {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::File::create(path)?;
        }
        Ok((files, top))
    });
    match laid_out {
        Ok((files, top)) => {
            for path in &top {
                on_created(path);
            }
            Ok((files, top))
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(dir);
            Err(e)
        }
    }
}

/// Where each of the offer's files goes under `dir`, and the top-level
/// items (see `create_placeholders`).
fn lay_out(offer: &Offer, dir: &Path) -> std::io::Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    // Keyed by `same_name_key`, as APFS compares names.
    let mut taken: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Offered folder path (as sent) -> where it was rebuilt.
    let mut folders: std::collections::HashMap<String, PathBuf> = std::collections::HashMap::new();
    let mut files = Vec::new();
    let mut top = Vec::new();
    for file in &offer.files {
        let parts = proto::name_parts(&file.name);
        let mut parent = dir.to_path_buf();
        let mut raw_prefix = String::new();
        for (i, part) in parts[..parts.len() - 1].iter().enumerate() {
            raw_prefix.push('/');
            raw_prefix.push_str(part);
            let folder = match folders.get(&raw_prefix) {
                Some(folder) => folder.clone(),
                None => {
                    let folder = claim(&parent, &crate::clipboard::safe_file_name(part), &mut taken);
                    folders.insert(raw_prefix.clone(), folder.clone());
                    if i == 0 {
                        top.push(folder.clone());
                    }
                    folder
                }
            };
            parent = folder;
        }
        let path = claim(&parent, &crate::clipboard::safe_file_name(parts[parts.len() - 1]), &mut taken);
        if parts.len() == 1 {
            top.push(path.clone());
        }
        files.push(path);
    }
    Ok((files, top))
}

/// How APFS tells names apart by default: ignoring case, and ignoring how
/// accented letters are composed (`é` as one character or as `e` plus an
/// accent, both legal and distinct on Windows).
fn same_name_key(path: &Path) -> String {
    crate::clipboard::composed(path).to_lowercase()
}

/// `parent/name`, or `parent/stem (2).ext` and so on, whichever nothing in
/// `taken` has yet (as APFS compares names); then it has.
fn claim(parent: &Path, name: &str, taken: &mut std::collections::HashSet<String>) -> PathBuf {
    let p = Path::new(name);
    let stem = p.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let mut path = parent.join(name);
    let mut n = 2;
    while !taken.insert(same_name_key(&path)) {
        path = parent.join(format!("{stem} ({n}){ext}"));
        n += 1;
    }
    path
}

/// Fills the files at `paths` from `reader`.
fn receive_into(reader: &mut proto::FrameReader<TcpStream>, paths: Vec<PathBuf>, progress: impl FnMut(u64)) -> std::io::Result<Vec<PathBuf>> {
    proto::receive_files(
        reader,
        |h| paths.get(h.index as usize).cloned().ok_or_else(|| std::io::Error::other(format!("file {} isn't in the offer", h.index))),
        progress,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use mwb_protocol::companion::FileInfo;
    use std::net::TcpListener;

    const KEY: &str = "SharedKey0123456";

    fn config() -> Config {
        serde_json::from_value(serde_json::json!({
            "security_key": KEY, "windows_ip": "unused", "machine_name": "mac", "machine_id": 3,
        }))
        .unwrap()
    }

    #[test]
    fn offers_made_at_once_get_different_ids() {
        let ids: Vec<u64> = (0..1000).map(|_| next_offer_id()).collect();
        assert!(ids.windows(2).all(|w| w[1] > w[0]));
    }

    #[test]
    fn a_fetch_creates_every_file_first_then_fills_them() {
        let dir = std::env::temp_dir().join(format!("mwb-companion-fetch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("one.txt"), b"first").unwrap();
        std::fs::write(src.join("two.txt"), b"second").unwrap();

        // A fake companion serving a "get" for drag 9.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let served = src.clone();
        let companion = std::thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            let read = s.try_clone().unwrap();
            let (mut w, mut r) = proto::open(s, read, KEY).unwrap();
            let hello: Hello = r.read_json(proto::HELLO).unwrap();
            assert_eq!((hello.op.as_deref(), hello.id), (Some("get"), Some(9)));
            proto::send_files(&mut w, &[(served.join("one.txt"), "one.txt".into()), (served.join("two.txt"), "one.txt".into())], |_| {}).unwrap();
        });

        // Two files with the same name, as from two different folders.
        let offer = Offer { id: 9, files: vec![FileInfo { name: "one.txt".into(), size: 5 }, FileInfo { name: "one.txt".into(), size: 6 }] };
        let (_w, mut r) = data_connection(addr, &config(), "get", 9).unwrap();
        let mut created = Vec::new();
        let dst = dir.join("dst");
        let (placeholders, _) = create_placeholders(&offer, &dst, |p| created.push((p.to_path_buf(), std::fs::metadata(p).unwrap().len()))).unwrap();
        let paths = receive_into(&mut r, placeholders, |_| {}).unwrap();
        companion.join().unwrap();

        assert_eq!(paths, vec![dst.join("one.txt"), dst.join("one (2).txt")]);
        assert_eq!(created, vec![(dst.join("one.txt"), 0), (dst.join("one (2).txt"), 0)], "both exist, empty, before any bytes");
        assert_eq!(std::fs::read(&paths[0]).unwrap(), b"first");
        assert_eq!(std::fs::read(&paths[1]).unwrap(), b"second");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn folders_are_rebuilt_and_only_top_level_items_are_handed_on() {
        let dst = std::env::temp_dir().join(format!("mwb-companion-folders-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dst);
        let names = ["photos/2026/a.jpg", "photos/b.jpg", "photos", "../evil.txt", "photos/2026/a.jpg", "Photos/c.jpg", "docs/readme", "docs/readme/notes.txt", "caf\u{e9}.txt", "cafe\u{301}.txt"];
        let offer = Offer { id: 1, files: names.iter().map(|n| FileInfo { name: n.to_string(), size: 0 }).collect() };
        let mut created = Vec::new();
        let (files, top) = create_placeholders(&offer, &dst, |p| created.push(p.to_path_buf())).unwrap();
        assert_eq!(files, vec![
            dst.join("photos/2026/a.jpg"),
            dst.join("photos/b.jpg"),
            dst.join("photos (2)"),
            dst.join("evil.txt"),
            dst.join("photos/2026/a (2).jpg"),
            // Another folder only by case: its own place on a case-blind disk.
            dst.join("Photos (3)/c.jpg"),
            // A file where a folder of the same name also goes.
            dst.join("docs/readme"),
            dst.join("docs/readme (2)/notes.txt"),
            // The same name composed two ways: one file to APFS.
            dst.join("caf\u{e9}.txt"),
            dst.join("cafe\u{301} (2).txt"),
        ]);
        assert_eq!(top, vec![dst.join("photos"), dst.join("photos (2)"), dst.join("evil.txt"), dst.join("Photos (3)"), dst.join("docs"), dst.join("caf\u{e9}.txt"), dst.join("cafe\u{301} (2).txt")]);
        assert_eq!(created, top);
        assert_eq!(top.len(), mwb_protocol::companion::top_level_count(&offer));
        assert!(files.iter().all(|f| f.is_file()));
        std::fs::remove_dir_all(&dst).unwrap();
    }
}
