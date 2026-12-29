// The link between a bridge and the Windows companion app
// (`windows/companion/`), which takes over file drag-and-drop on the
// Windows side: catching drags that leave Windows, and starting drags of
// files that arrive. Mouse Without Borders itself can only hand over a
// single dragged file and always saves it to a fixed folder.
//
// The bridge connects to the companion on `COMPANION_PORT`. Every
// connection uses MWB's v0.102 encryption (also when PowerToys itself is on
// a later version) with the same security key
// (`open_encrypted_stream`), then carries frames: a 16-byte header (type
// u32, reserved u32, payload length u64, little-endian) and the payload,
// zero-padded to a multiple of 16 bytes so the CBC stream stays block
// aligned. A connection's first frame is `HELLO`: one long-lived control
// connection carries small JSON messages both ways, and each file transfer
// gets a short data connection of its own, so a big file never holds up a
// control message. The bridge opens every connection (only the companion
// listens), which keeps firewall setup to one inbound rule on Windows.
// The C# side mirrors this file: `windows/companion/Protocol.cs`.

use std::io::{Read, Write};

use serde::{Deserialize, Serialize};

use crate::mwb_protocol::{open_encrypted_stream, CbcState, EncryptedStream};

pub const COMPANION_PORT: u16 = 15102;

/// Sent in `Hello`, so the companion can tell when the bridge is from a
/// different version of this repo. 2: `Inactive` carries `drag_over` and
/// `let_go` (version 1, sent as no version at all, had only `button_held`).
/// 3: an offer's file names can be relative paths (`folder/sub/a.txt`,
/// always `/`), so folders carry across; an older receiver flattens them.
/// 4: `CANCEL` goes both ways and stops a transfer (an older peer ignores
/// it, and only sees its data connection close).
/// 5: `LEFT_AT` (an older companion ignores it).
pub const PROTOCOL_VERSION: u32 = 5;

/// First frame on every connection.
pub const HELLO: u32 = 1;
// Control connection, bridge -> companion.
/// This machine just became the active one (MWB's MachineSwitched): if a
/// drag was going on on Windows, it's now over this machine.
pub const ACTIVE: u32 = 2;
/// Control left this machine (MWB's HideMouse), `Inactive` payload.
pub const INACTIVE: u32 = 3;
/// Files dragged on this machine went to Windows: start a Windows drag of
/// them under the cursor. `Offer` payload; the bytes follow over a `put`
/// data connection.
pub const OFFER_TO_WINDOWS: u32 = 4;
/// Either way: stop offer `id` (`Cancel` payload). Its transfer is given
/// up on both sides, which close its data connection, a drag of it ends
/// without a drop, and a copy of it never reaches the clipboard. The side
/// that cancels sends this first, then closes its end, so the other side
/// knows the closed connection was a cancel, not a failure. A cancel that
/// comes before the data connection makes that connection be refused.
pub const CANCEL: u32 = 7;
/// Files copied on this machine: put them on Windows' clipboard once they
/// arrive. `Offer` payload; the bytes follow over a `put` data connection.
pub const CLIPBOARD_TO_WINDOWS: u32 = 8;
/// After an `ACTIVE`: where the cursor left Windows' desktop to come here
/// (`LeftAt` payload), so the companion can put it back there rather than
/// where PowerToys parks it. Not sent when it didn't cross an edge.
pub const LEFT_AT: u32 = 9;
// Control connection, companion -> bridge.
/// Files dragged on Windows went to this machine. `Offer` payload; fetch
/// the bytes over a `get` data connection.
pub const OFFER_TO_MAC: u32 = 5;
/// Files copied on Windows: fetch them (a `get` data connection) and put
/// them on this machine's clipboard. `Offer` payload.
pub const CLIPBOARD_TO_MAC: u32 = 6;
// Data connections: per file a header, its bytes in chunks, an end; then
// one `DONE` after the last file.
pub const FILE_HEADER: u32 = 10;
pub const FILE_CHUNK: u32 = 11;
pub const FILE_END: u32 = 12;
pub const DONE: u32 = 13;

/// Bytes per `FILE_CHUNK` frame.
pub const CHUNK_SIZE: usize = 1 << 20;
/// Biggest frame accepted, so a corrupt length can't allocate gigabytes, and
/// sent. Room for an offer of `MAX_OFFER_FILES` with long names. (4 MiB
/// before 2026-12-23, so an older companion drops the link on a huge one.)
pub const MAX_FRAME: u64 = 32 << 20;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    /// "control", "copies" or "data". The companion carries drags for one
    /// bridge at a time, on its "control" connection: a new one replaces the
    /// last. A bridge that only does file copies connects as "copies", with
    /// just CLIPBOARD_TO_WINDOWS, CLIPBOARD_TO_MAC and CANCEL on it, next to
    /// the others. (A companion from before 2026-12-23 hangs up on that.)
    pub role: String,
    pub name: String,
    /// Data connections: "get" (companion sends the offer's files) or "put"
    /// (bridge sends them).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    /// `PROTOCOL_VERSION`; missing (0) from bridges before it existed.
    #[serde(default)]
    pub version: u32,
}

impl Hello {
    pub fn control(name: &str) -> Self {
        Self { role: "control".into(), name: name.into(), op: None, id: None, version: PROTOCOL_VERSION }
    }

    pub fn copies(name: &str) -> Self {
        Self { role: "copies".into(), ..Self::control(name) }
    }

    pub fn data(name: &str, op: &str, id: u64) -> Self {
        Self { role: "data".into(), name: name.into(), op: Some(op.into()), id: Some(id), version: PROTOCOL_VERSION }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct FileInfo {
    pub name: String,
    pub size: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    pub id: u64,
    pub files: Vec<FileInfo>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Inactive {
    /// Whether a drag from Windows was still over this machine, not let go,
    /// when control left: it's going back to Windows. Otherwise any drag
    /// the companion caught ended here, and it ends Windows' leftover drag.
    /// Deliberately not the button state: the button may be held for
    /// something else entirely (a drag that started here) by then.
    pub drag_over: bool,
    /// Whether the left button was held: what companions before version 2
    /// go by instead (they ignore `drag_over`), still sent for them.
    #[serde(default)]
    pub button_held: bool,
    /// Whether the left button was let go of on this machine since control
    /// came here (or the connection to Windows was lost meanwhile). A drag
    /// from Windows that wasn't let go here is coming back, even when no
    /// drop of it started here (a quick bounce beats the offer, or it
    /// carried no files); one that was ended here, even before its offer
    /// was taken.
    #[serde(default)]
    pub let_go: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct LeftAt {
    /// The edge of Windows' whole desktop: "left", "right", "top", "bottom".
    pub edge: String,
    /// How far along that edge, 0..=1, from the top or the left.
    pub along: f64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Cancel {
    pub id: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct FileHeader {
    pub index: u32,
    pub name: String,
    pub size: u64,
}

/// Writes frames to one direction of an encrypted connection.
pub struct FrameWriter<S: Write> {
    stream: S,
    cipher: CbcState,
    chain: [u8; 16],
}

/// Reads frames from the other direction.
pub struct FrameReader<S: Read> {
    stream: S,
    cipher: CbcState,
    chain: [u8; 16],
}

/// Sets up encryption on a fresh connection (both sides call this, each
/// writing first) and splits it into a writer on `stream` and a reader on
/// `read_half` (a second handle to the same connection, e.g.
/// `TcpStream::try_clone`).
pub fn open<S: Read + Write, R: Read>(mut stream: S, read_half: R, security_key: &str) -> std::io::Result<(FrameWriter<S>, FrameReader<R>)> {
    let EncryptedStream { cipher, write_chain, read_chain } = open_encrypted_stream(&mut stream, security_key)?;
    Ok((
        FrameWriter { stream, cipher: cipher.clone(), chain: write_chain },
        FrameReader { stream: read_half, cipher, chain: read_chain },
    ))
}

fn padded(len: usize) -> usize {
    len.div_ceil(16) * 16
}

impl<S: Write> FrameWriter<S> {
    pub fn write_frame(&mut self, frame_type: u32, payload: &[u8]) -> std::io::Result<()> {
        if payload.len() as u64 > MAX_FRAME {
            return Err(std::io::Error::other(format!("a message of {} bytes is too big to send", payload.len())));
        }
        let mut buf = vec![0u8; 16 + padded(payload.len())];
        buf[0..4].copy_from_slice(&frame_type.to_le_bytes());
        buf[8..16].copy_from_slice(&(payload.len() as u64).to_le_bytes());
        buf[16..16 + payload.len()].copy_from_slice(payload);
        self.stream.write_all(&self.cipher.encrypt(&mut self.chain, &buf))
    }

    pub fn write_json<T: Serialize>(&mut self, frame_type: u32, value: &T) -> std::io::Result<()> {
        let json = serde_json::to_vec(value).map_err(std::io::Error::other)?;
        self.write_frame(frame_type, &json)
    }

    pub fn get_ref(&self) -> &S {
        &self.stream
    }
}

impl<S: Read> FrameReader<S> {
    pub fn read_frame(&mut self) -> std::io::Result<(u32, Vec<u8>)> {
        let mut header = [0u8; 16];
        self.stream.read_exact(&mut header)?;
        let header = self.cipher.decrypt(&mut self.chain, &header);
        let frame_type = u32::from_le_bytes(header[0..4].try_into().unwrap());
        let len = u64::from_le_bytes(header[8..16].try_into().unwrap());
        if len > MAX_FRAME {
            return Err(std::io::Error::other(format!("frame of {len} bytes is too big (wrong security key?)")));
        }
        let mut body = vec![0u8; padded(len as usize)];
        self.stream.read_exact(&mut body)?;
        let mut body = self.cipher.decrypt(&mut self.chain, &body);
        body.truncate(len as usize);
        Ok((frame_type, body))
    }

    pub fn get_ref(&self) -> &S {
        &self.stream
    }

    /// Reads one frame, which must be of `expected` type, as JSON.
    pub fn read_json<T: for<'de> Deserialize<'de>>(&mut self, expected: u32) -> std::io::Result<T> {
        let (frame_type, body) = self.read_frame()?;
        if frame_type != expected {
            return Err(std::io::Error::other(format!("expected frame {expected}, got {frame_type}")));
        }
        serde_json::from_slice(&body).map_err(std::io::Error::other)
    }
}

/// The files to offer for `paths` (files and folders, as dragged or
/// copied), each with the name it's offered under: a file's own name, or
/// for a file inside a folder its path from that folder down
/// (`folder/sub/a.txt`). Folders are walked in name order; symbolic links
/// to folders aren't followed (they could loop), and empty folders carry
/// nothing, so they don't arrive. Also returns what couldn't be read.
pub fn expand_offer_paths(paths: &[std::path::PathBuf]) -> (Vec<(std::path::PathBuf, String)>, Vec<std::path::PathBuf>) {
    expand_capped(paths, MAX_OFFER_FILES)
}

/// `expand_offer_paths` stopping at `cap` files: whatever is left (the
/// rest of a folder, later folders and files) is reported as skipped.
fn expand_capped(paths: &[std::path::PathBuf], cap: usize) -> (Vec<(std::path::PathBuf, String)>, Vec<std::path::PathBuf>) {
    // False once the offer is full: everything after that is left out.
    fn walk(dir: &std::path::Path, prefix: &str, cap: usize, out: &mut Vec<(std::path::PathBuf, String)>, skipped: &mut Vec<std::path::PathBuf>) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else {
            skipped.push(dir.to_path_buf());
            return true;
        };
        let mut entries: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        entries.sort();
        for path in entries {
            if out.len() >= cap {
                skipped.push(dir.to_path_buf());
                return false;
            }
            let name = format!("{prefix}/{}", offer_part(&path));
            let is_link = std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink());
            match std::fs::metadata(&path) {
                Ok(m) if m.is_file() && readable(&path) => out.push((path, name)),
                Ok(m) if m.is_dir() && !is_link => {
                    if !walk(&path, &name, cap, out, skipped) {
                        return false;
                    }
                }
                _ => skipped.push(path),
            }
        }
        true
    }
    let mut out = Vec::new();
    let mut skipped = Vec::new();
    for path in paths {
        if out.len() >= cap {
            skipped.push(path.clone());
            continue;
        }
        let name = offer_part(path);
        match std::fs::metadata(path) {
            Ok(m) if m.is_file() && readable(path) => out.push((path.clone(), name)),
            Ok(m) if m.is_dir() => {
                walk(path, &name, cap, &mut out, &mut skipped);
            }
            _ => skipped.push(path.clone()),
        }
    }
    (out, skipped)
}

/// Whether a file can be opened: one that can't would arrive empty.
fn readable(path: &std::path::Path) -> bool {
    std::fs::File::open(path).is_ok()
}

/// How many files one offer may carry: past that, a dragged folder (the
/// whole disk, say) is cut short and the rest reported as skipped.
pub const MAX_OFFER_FILES: usize = 50_000;

/// A path's last part as it goes into an offered name. A Mac file name can
/// contain a backslash, which receivers read as a separator (older senders
/// use it), so it's sent as `_`.
fn offer_part(path: &std::path::Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().replace('\\', "_")
}

/// An offered name's path parts, for a receiver to rebuild it under its
/// own folder: split on `/` (and `\\`), with empty, `.` and `..` parts
/// dropped so nothing can land outside that folder. Never empty.
pub fn name_parts(name: &str) -> Vec<&str> {
    let parts: Vec<&str> = name.split(['/', '\\']).filter(|p| !p.is_empty() && *p != "." && *p != "..").collect();
    if parts.is_empty() { vec!["file"] } else { parts }
}

/// How many top-level items an offer rebuilds into: each loose file, plus
/// one folder per distinct folder name its other files are inside.
pub fn top_level_count(offer: &Offer) -> usize {
    let mut folders = std::collections::HashSet::new();
    let mut loose = 0;
    for file in &offer.files {
        let parts = name_parts(&file.name);
        if parts.len() > 1 {
            folders.insert(parts[0]);
        } else {
            loose += 1;
        }
    }
    loose + folders.len()
}

/// Sends files over a data connection whose `HELLO` is done: per file a
/// header, its bytes, an end, then `DONE`. `progress` gets the number of
/// bytes of each chunk once it's sent.
pub fn send_files<S: Write>(writer: &mut FrameWriter<S>, files: &[(std::path::PathBuf, String)], mut progress: impl FnMut(u64)) -> std::io::Result<()> {
    let mut buf = vec![0u8; CHUNK_SIZE];
    for (index, (path, name)) in files.iter().enumerate() {
        // A file that went away (or can't be read) since the offer goes
        // empty, so the others still arrive at their indexes.
        let (mut file, size): (Box<dyn Read>, u64) = match std::fs::File::open(path) {
            Ok(f) => {
                let size = f.metadata().map(|m| m.len()).unwrap_or(0);
                // No more than the header says, should it grow meanwhile.
                (Box::new(f.take(size)), size)
            }
            Err(e) => {
                eprintln!("[companion] Couldn't read {}, sending it empty: {e}", path.display());
                (Box::new(std::io::empty()), 0)
            }
        };
        writer.write_json(FILE_HEADER, &FileHeader { index: index as u32, name: name.clone(), size })?;
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            writer.write_frame(FILE_CHUNK, &buf[..n])?;
            progress(n as u64);
        }
        writer.write_frame(FILE_END, &[])?;
    }
    writer.write_frame(DONE, &[])
}

/// Receives files sent by `send_files`, writing file `index` to
/// `dest(index, header)` as it arrives, and passing the size of each chunk
/// written to `progress`. Returns the paths written, in order.
pub fn receive_files<R: Read>(
    reader: &mut FrameReader<R>,
    mut dest: impl FnMut(&FileHeader) -> std::io::Result<std::path::PathBuf>,
    mut progress: impl FnMut(u64),
) -> std::io::Result<Vec<std::path::PathBuf>> {
    let mut written = Vec::new();
    let mut current: Option<(std::fs::File, u64, FileHeader)> = None;
    loop {
        let (frame_type, body) = reader.read_frame()?;
        match frame_type {
            FILE_HEADER => {
                let header: FileHeader = serde_json::from_slice(&body).map_err(std::io::Error::other)?;
                let path = dest(&header)?;
                current = Some((std::fs::File::create(&path)?, 0, header));
                written.push(path);
            }
            FILE_CHUNK => {
                let Some((file, received, _)) = current.as_mut() else {
                    return Err(std::io::Error::other("file data before its header"));
                };
                file.write_all(&body)?;
                *received += body.len() as u64;
                progress(body.len() as u64);
            }
            FILE_END => {
                // Closed, not flushed to disk: a flush per file made folders
                // of small files some 50 times slower, and other programs
                // see the whole file either way.
                let Some((_, received, header)) = current.take() else {
                    return Err(std::io::Error::other("file end before its header"));
                };
                // Changed size since it was offered (a log still being
                // written): kept as it came, and the rest still arrive.
                if received != header.size {
                    eprintln!("[companion] {} arrived with {received} of {} bytes (it changed while being sent).", header.name, header.size);
                }
            }
            DONE => return Ok(written),
            other => return Err(std::io::Error::other(format!("unexpected frame {other} in a file transfer"))),
        }
    }
}

#[derive(Debug)]
struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the transfer was cancelled")
    }
}

impl std::error::Error for Cancelled {}

/// The error a cancelled transfer ends with.
pub fn cancelled_error() -> std::io::Error {
    std::io::Error::other(Cancelled)
}

/// Whether a transfer ended because someone cancelled it, not because
/// something went wrong.
pub fn is_cancelled(e: &std::io::Error) -> bool {
    e.get_ref().is_some_and(|inner| inner.is::<Cancelled>())
}

/// How long a failed transfer waits to hear that it was cancelled: the
/// other side says so on the control connection and then cuts the data
/// connection, and the two can be seen here in either order.
const CANCEL_GRACE: std::time::Duration = std::time::Duration::from_millis(300);

/// The transfers going on on this side, for showing their progress and
/// cancelling them.
#[derive(Default)]
pub struct Transfers {
    active: std::sync::Mutex<std::collections::HashMap<u64, std::sync::Arc<Transfer>>>,
    /// Offers cancelled lately, so a transfer of one that only starts
    /// afterwards is refused. The last few are kept.
    cancelled: std::sync::Mutex<std::collections::VecDeque<u64>>,
}

struct Transfer {
    sending: bool,
    total: u64,
    done: std::sync::atomic::AtomicU64,
    cancelled: std::sync::atomic::AtomicBool,
    started: std::time::Instant,
    /// A handle to its data connection, to cut it on a cancel.
    stream: std::sync::Mutex<Option<std::net::TcpStream>>,
}

/// One transfer's progress, as `Transfers::active` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
    pub id: u64,
    pub sending: bool,
    pub total: u64,
    pub done: u64,
    pub running_for: std::time::Duration,
}

/// A running transfer; it's over when this is dropped.
pub struct TransferGuard<'a> {
    transfers: &'a Transfers,
    id: u64,
    transfer: std::sync::Arc<Transfer>,
}

const REMEMBERED_CANCELS: usize = 64;

impl Transfers {
    /// Starts tracking offer `id`'s transfer of `total` bytes. `None` if
    /// it was cancelled already.
    pub fn begin(&self, id: u64, sending: bool, total: u64) -> Option<TransferGuard<'_>> {
        use std::sync::atomic::{AtomicBool, AtomicU64};
        let transfer = std::sync::Arc::new(Transfer {
            sending,
            total,
            done: AtomicU64::new(0),
            cancelled: AtomicBool::new(false),
            started: std::time::Instant::now(),
            stream: std::sync::Mutex::new(None),
        });
        self.active.lock().unwrap().insert(id, transfer.clone());
        let guard = TransferGuard { transfers: self, id, transfer };
        // Looked at last, or a cancel just before that would be missed.
        if self.cancelled.lock().unwrap().contains(&id) {
            return None;
        }
        Some(guard)
    }

    /// Cancels offer `id`: its transfer stops (its data connection is cut)
    /// if it's running, and is refused if it hasn't started yet. Whether it
    /// was running.
    pub fn cancel(&self, id: u64) -> bool {
        {
            let mut cancelled = self.cancelled.lock().unwrap();
            if !cancelled.contains(&id) {
                if cancelled.len() == REMEMBERED_CANCELS {
                    cancelled.pop_front();
                }
                cancelled.push_back(id);
            }
        }
        let Some(transfer) = self.active.lock().unwrap().get(&id).cloned() else { return false };
        transfer.cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(stream) = transfer.stream.lock().unwrap().as_ref() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        true
    }

    /// Whether offer `id` was cancelled lately.
    pub fn was_cancelled(&self, id: u64) -> bool {
        self.cancelled.lock().unwrap().contains(&id)
    }

    /// The ids of the transfers running now.
    pub fn ids(&self) -> Vec<u64> {
        self.active.lock().unwrap().keys().copied().collect()
    }

    /// How the running transfers are getting on, oldest first.
    pub fn active(&self) -> Vec<Progress> {
        use std::sync::atomic::Ordering;
        let mut list: Vec<Progress> = self
            .active
            .lock()
            .unwrap()
            .iter()
            .map(|(&id, t)| Progress {
                id,
                sending: t.sending,
                total: t.total,
                done: t.done.load(Ordering::Relaxed),
                running_for: t.started.elapsed(),
            })
            .collect();
        list.sort_by(|a, b| b.running_for.cmp(&a.running_for).then(a.id.cmp(&b.id)));
        list
    }
}

impl TransferGuard<'_> {
    /// The transfer's data connection, cut if it's cancelled (at once, if
    /// that happened already).
    pub fn attach(&self, stream: &std::net::TcpStream) {
        let mut slot = self.transfer.stream.lock().unwrap();
        match stream.try_clone() {
            Ok(handle) => *slot = Some(handle),
            Err(e) => eprintln!("[companion] Can't cancel transfer {} once started: {e}", self.id),
        }
        if self.cancelled() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }

    /// `n` more bytes went through.
    pub fn add(&self, n: u64) {
        self.transfer.done.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn cancelled(&self) -> bool {
        self.transfer.cancelled.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// `result`, or `cancelled_error` instead of the error a cancel caused.
    pub fn outcome<T>(&self, result: std::io::Result<T>) -> std::io::Result<T> {
        if result.is_err() {
            let failed = std::time::Instant::now();
            while !self.cancelled() && failed.elapsed() < CANCEL_GRACE {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        match result {
            Err(_) if self.cancelled() => Err(cancelled_error()),
            other => other,
        }
    }
}

impl Drop for TransferGuard<'_> {
    fn drop(&mut self) {
        let mut active = self.transfers.active.lock().unwrap();
        if active.get(&self.id).is_some_and(|t| std::sync::Arc::ptr_eq(t, &self.transfer)) {
            active.remove(&self.id);
        }
    }
}

/// Transfers that finish this quickly are never shown.
pub const SHOW_PROGRESS_AFTER: std::time::Duration = std::time::Duration::from_secs(1);

/// A size the way the trays show it: KB, MB or GB.
pub fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b < MB {
        format!("{} KB", (b / KB).ceil() as u64)
    } else if b < 10.0 * MB {
        format!("{:.1} MB", b / MB)
    } else if b < GB {
        format!("{} MB", (b / MB).round() as u64)
    } else {
        format!("{:.1} GB", b / GB)
    }
}

/// The share done, in whole percent (never 100 before the end).
pub fn percent(done: u64, total: u64) -> u64 {
    if total == 0 { if done == 0 { 0 } else { 100 } } else { (done.min(total) as u128 * 100 / total as u128) as u64 }
}

/// One line about the transfers in `list` that have run for a second or
/// more, with the machine at the other end called `peer`, and the overall
/// percentage; `None` while there are none. E.g. "Sending to Windows:
/// 120 MB of 260 MB (46%)".
pub fn progress_line(list: &[Progress], peer: &str) -> Option<(String, u64)> {
    let shown: Vec<&Progress> = list.iter().filter(|p| p.running_for >= SHOW_PROGRESS_AFTER).collect();
    if shown.is_empty() {
        return None;
    }
    let done: u64 = shown.iter().map(|p| p.done).sum();
    let total: u64 = shown.iter().map(|p| p.total).sum();
    let pct = percent(done, total);
    let sending = shown.iter().filter(|p| p.sending).count();
    let what = match (shown.len(), sending) {
        (1, 1) => format!("Sending to {peer}"),
        (1, _) => format!("Receiving from {peer}"),
        (n, s) if s == n => format!("Sending {n} transfers to {peer}"),
        (n, 0) => format!("Receiving {n} transfers from {peer}"),
        (n, _) => format!("{n} transfers with {peer}"),
    };
    Some((format!("{what}: {} of {} ({pct}%)", format_size(done), format_size(total)), pct))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    const KEY: &str = "SharedKey0123456";

    fn pair() -> ((FrameWriter<UnixStream>, FrameReader<UnixStream>), (FrameWriter<UnixStream>, FrameReader<UnixStream>)) {
        let (a, b) = UnixStream::pair().unwrap();
        let b_side = std::thread::spawn(move || {
            let read = b.try_clone().unwrap();
            open(b, read, KEY).unwrap()
        });
        let read = a.try_clone().unwrap();
        let a_side = open(a, read, KEY).unwrap();
        (a_side, b_side.join().unwrap())
    }

    #[test]
    fn folders_expand_to_their_files_with_relative_names() {
        let root = std::env::temp_dir().join(format!("mwb-expand-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("photos/2026")).unwrap();
        std::fs::create_dir_all(root.join("photos/empty")).unwrap();
        std::fs::write(root.join("photos/b.jpg"), b"b").unwrap();
        std::fs::write(root.join("photos/2026/a.jpg"), b"a").unwrap();
        std::fs::write(root.join("notes.txt"), b"n").unwrap();
        // A backslash is just a character in a Mac file name.
        std::fs::write(root.join("photos/Q3\\c.pdf"), b"c").unwrap();
        std::os::unix::fs::symlink(root.join("photos"), root.join("photos/loop")).unwrap();
        let (files, skipped) = expand_offer_paths(&[root.join("photos"), root.join("notes.txt"), root.join("missing")]);
        let names: Vec<&str> = files.iter().map(|(_, n)| n.as_str()).collect();
        assert_eq!(names, vec!["photos/2026/a.jpg", "photos/Q3_c.pdf", "photos/b.jpg", "notes.txt"]);
        assert_eq!(files[0].0, root.join("photos/2026/a.jpg"));
        assert_eq!(skipped, vec![root.join("photos/loop"), root.join("missing")]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_offer_stops_at_its_cap_across_folders_and_files() {
        let root = std::env::temp_dir().join(format!("mwb-expand-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for f in ["a/1", "a/2", "b/1", "b/2", "c"] {
            std::fs::create_dir_all(root.join(f).parent().unwrap()).unwrap();
            std::fs::write(root.join(f), b"x").unwrap();
        }
        let (files, skipped) = expand_capped(&[root.join("a"), root.join("b"), root.join("c")], 3);
        let names: Vec<&str> = files.iter().map(|(_, n)| n.as_str()).collect();
        assert_eq!(names, vec!["a/1", "a/2", "b/1"]);
        assert_eq!(skipped, vec![root.join("b"), root.join("c")]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_file_that_changed_size_doesnt_stop_the_rest() {
        let dir = std::env::temp_dir().join(format!("mwb-companion-resized-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ((mut aw, _ar), (_bw, mut br)) = pair();
        let sender = std::thread::spawn(move || {
            // Offered at 10 bytes, only 5 left by the time it's sent.
            aw.write_json(FILE_HEADER, &FileHeader { index: 0, name: "log.txt".into(), size: 10 }).unwrap();
            aw.write_frame(FILE_CHUNK, b"short").unwrap();
            aw.write_frame(FILE_END, &[]).unwrap();
            aw.write_json(FILE_HEADER, &FileHeader { index: 1, name: "next.txt".into(), size: 2 }).unwrap();
            aw.write_frame(FILE_CHUNK, b"ok").unwrap();
            aw.write_frame(FILE_END, &[]).unwrap();
            aw.write_frame(DONE, &[]).unwrap();
        });
        let written = receive_files(&mut br, |h| Ok(dir.join(&h.name)), |_| {}).unwrap();
        sender.join().unwrap();
        assert_eq!(std::fs::read(&written[0]).unwrap(), b"short");
        assert_eq!(std::fs::read(&written[1]).unwrap(), b"ok");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn top_level_items_are_loose_files_and_distinct_folders() {
        let offer = |names: &[&str]| Offer { id: 1, files: names.iter().map(|n| FileInfo { name: n.to_string(), size: 0 }).collect() };
        assert_eq!(top_level_count(&offer(&["a.txt", "b.txt"])), 2);
        assert_eq!(top_level_count(&offer(&["photos/a.jpg", "photos/2026/b.jpg", "notes.txt"])), 2);
        assert_eq!(top_level_count(&offer(&["photos", "photos/a.jpg"])), 2);
        assert_eq!(top_level_count(&offer(&["a.txt", "a.txt"])), 2);
    }

    #[test]
    fn name_parts_cannot_climb_out() {
        assert_eq!(name_parts("photos/2026/a.jpg"), vec!["photos", "2026", "a.jpg"]);
        assert_eq!(name_parts("../../etc/passwd"), vec!["etc", "passwd"]);
        assert_eq!(name_parts("a\\b/./c"), vec!["a", "b", "c"]);
        assert_eq!(name_parts("/"), vec!["file"]);
        assert_eq!(name_parts(".."), vec!["file"]);
    }

    #[test]
    fn frames_round_trip_both_ways_including_unaligned_payloads() {
        let ((mut aw, mut ar), (mut bw, mut br)) = pair();
        aw.write_json(HELLO, &Hello::control("mac")).unwrap();
        aw.write_frame(ACTIVE, &[]).unwrap();
        bw.write_json(OFFER_TO_MAC, &Offer { id: 7, files: vec![FileInfo { name: "a b.txt".into(), size: 3 }] }).unwrap();

        let hello: Hello = br.read_json(HELLO).unwrap();
        assert_eq!(hello.name, "mac");
        assert_eq!(br.read_frame().unwrap(), (ACTIVE, vec![]));
        let offer: Offer = ar.read_json(OFFER_TO_MAC).unwrap();
        assert_eq!(offer.files[0].name, "a b.txt");
    }

    #[test]
    fn a_full_offer_with_long_names_fits_in_a_frame() {
        let name = "a folder with a long name/".repeat(10);
        let offer = Offer { id: 1, files: (0..MAX_OFFER_FILES).map(|i| FileInfo { name: format!("{name}{i}.jpg"), size: 1 << 30 }).collect() };
        let ((mut aw, _ar), (_bw, mut br)) = pair();
        let sender = std::thread::spawn(move || aw.write_json(OFFER_TO_WINDOWS, &offer).unwrap());
        let received: Offer = br.read_json(OFFER_TO_WINDOWS).unwrap();
        sender.join().unwrap();
        assert_eq!(received.files.len(), MAX_OFFER_FILES);
    }

    #[test]
    fn the_wire_format_is_what_the_csharp_side_expects() {
        // Hello's optional fields are left out, not sent as null.
        let json = serde_json::to_string(&Hello::data("mac", "get", 3)).unwrap();
        assert_eq!(json, r#"{"role":"data","name":"mac","op":"get","id":3,"version":5}"#);
        let json = serde_json::to_string(&Hello::control("mac")).unwrap();
        assert_eq!(json, r#"{"role":"control","name":"mac","version":5}"#);
        assert_eq!(
            serde_json::to_string(&Inactive { drag_over: true, button_held: false, let_go: false }).unwrap(),
            r#"{"drag_over":true,"button_held":false,"let_go":false}"#
        );
        assert_eq!(serde_json::to_string(&LeftAt { edge: "left".into(), along: 0.5 }).unwrap(), r#"{"edge":"left","along":0.5}"#);
        // A hello from before versions existed still parses.
        let old: Hello = serde_json::from_str(r#"{"role":"control","name":"mac"}"#).unwrap();
        assert_eq!(old.version, 0);
    }

    #[test]
    fn files_survive_a_transfer_in_order() {
        let dir = std::env::temp_dir().join(format!("mwb-companion-files-{}", std::process::id()));
        let (src, dst) = (dir.join("src"), dir.join("dst"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        let big: Vec<u8> = (0..CHUNK_SIZE + 1000).map(|i| (i % 251) as u8).collect();
        std::fs::write(src.join("big.bin"), &big).unwrap();
        std::fs::write(src.join("empty.txt"), b"").unwrap();

        let ((mut aw, _ar), (_bw, mut br)) = pair();
        let files = vec![(src.join("big.bin"), "big.bin".to_string()), (src.join("empty.txt"), "empty.txt".to_string())];
        let sender = std::thread::spawn(move || {
            let mut sent = 0;
            send_files(&mut aw, &files, |n| sent += n).unwrap();
            sent
        });
        let mut received = 0;
        let written = receive_files(&mut br, |h| Ok(dst.join(&h.name)), |n| received += n).unwrap();
        assert_eq!(sender.join().unwrap(), big.len() as u64);
        assert_eq!(received, big.len() as u64);

        assert_eq!(written, vec![dir.join("dst/big.bin"), dir.join("dst/empty.txt")]);
        assert_eq!(std::fs::read(&written[0]).unwrap(), big);
        assert_eq!(std::fs::read(&written[1]).unwrap(), b"");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_cancel_cuts_a_running_transfer_and_refuses_a_later_one() {
        use std::net::{TcpListener, TcpStream};
        let transfers = Transfers::default();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().unwrap();

        let guard = transfers.begin(1, false, 100).unwrap();
        guard.attach(&client);
        guard.add(40);
        assert_eq!(transfers.active()[0].done, 40);
        assert!(transfers.cancel(1));
        assert!(guard.cancelled());
        // The other end sees the connection close.
        assert_eq!(server.read(&mut [0u8; 1]).unwrap(), 0);
        assert!(is_cancelled(&guard.outcome::<()>(Err(std::io::Error::other("broken pipe"))).unwrap_err()));
        drop(guard);
        assert!(transfers.active().is_empty());

        // Cancelled before it began: refused.
        assert!(!transfers.cancel(2));
        assert!(transfers.begin(2, true, 1).is_none());
        assert!(transfers.begin(3, true, 1).is_some());
    }

    #[test]
    fn progress_reads_well_and_quick_transfers_are_not_shown() {
        use std::time::Duration;
        let p = |id, sending, done, total, secs| Progress { id, sending, total, done, running_for: Duration::from_secs(secs) };
        assert_eq!(progress_line(&[p(1, true, 5, 10, 0)], "Windows"), None);
        assert_eq!(
            progress_line(&[p(1, true, 120 << 20, 260 << 20, 2)], "Windows"),
            Some(("Sending to Windows: 120 MB of 260 MB (46%)".to_string(), 46))
        );
        assert_eq!(progress_line(&[p(1, false, 512, 3 << 20, 2)], "alan-mac").unwrap().0, "Receiving from alan-mac: 1 KB of 3.0 MB (0%)");
        assert_eq!(progress_line(&[p(1, false, 1, 2, 2), p(2, true, 1, 2, 5)], "W").unwrap().0, "2 transfers with W: 1 KB of 1 KB (50%)");
        assert_eq!(format_size(3 << 30), "3.0 GB");
        assert_eq!(percent(0, 0), 0);
        assert_eq!(percent(99, 100), 99);
        assert_eq!(percent(200, 100), 100);
    }
}
