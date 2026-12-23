// Windows <-> Linux clipboard sync: plain text, images and files, both ways,
// with `wl-copy` and `wl-paste`. Text and images up to about 1MB go over the
// message connection. Bigger images, and files, go over a connection of
// their own (`mwb_protocol::big_path`), or, for files, through the Windows
// companion when it's connected (see `companion`). See PROTOCOL.md's
// clipboard sections.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use mwb_protocol::big_path::{self, FILE_LISTEN_PORT, Item, safe_file_name};
use mwb_protocol::clipboard_sync::Synced;
use mwb_protocol::companion::{self as proto, Offer};
use mwb_protocol::config::Config;
use mwb_protocol::file_uri::{parse_uri_list, percent_encode_path};
use mwb_protocol::mwb_protocol::*;
use mwb_protocol::rich_text::RichText;

use crate::companion::Link;

/// Shared state between the client connection's receive loop, the file-
/// server listener (port 15100), and the local clipboard-watcher thread —
/// bundled together since nearly every clipboard-related function needs at
/// least one of these. Cloning is just cloning the inner `Arc`s.
#[derive(Clone)]
pub struct ClipboardShared {
    // What the watcher doesn't send (back) to Windows.
    synced: Arc<Mutex<Synced<Content>>>,
    // Counts everything that's new on either side's clipboard, so something
    // big that takes a while to arrive doesn't land over a newer copy.
    latest: Arc<AtomicU64>,
    // To the clipboard thread, which puts everything from Windows on the
    // clipboard, in order (see `put_if_latest`).
    puts: Sender<(u64, Put)>,
    // Counts the copies made here that go to Windows.
    copies: Arc<AtomicU64>,
    // A file or a big image copied here, waiting for Windows to fetch it
    // (see `push_to_windows`), and which copy it was.
    pending_outbound: Arc<Mutex<Option<(u64, Item)>>>,
    // Windows' own machine ID, learned from the Src field of anything it's
    // sent us — needed to address a MachineSwitched package directly to
    // it. Persisted here (not just a per-connection local) so a reconnect
    // doesn't forget it and go a full round without being able to send
    // MachineSwitched — it's the same physical Windows install and this
    // essentially never changes short of a PowerToys reset.
    peer_machine_id: Arc<Mutex<Option<u32>>>,
}

type Put = Box<dyn FnOnce() + Send>;

impl ClipboardShared {
    pub fn new() -> Self {
        let latest = Arc::new(AtomicU64::new(0));
        let (puts, rx) = mpsc::channel::<(u64, Put)>();
        let newest = latest.clone();
        std::thread::spawn(move || {
            for (number, put) in rx {
                if newest.load(Ordering::SeqCst) == number {
                    put();
                } else {
                    println!("(clipboard: something newer was copied while that arrived, not putting it on the clipboard)");
                }
            }
        });
        Self {
            synced: Arc::new(Mutex::new(Synced::new(None))),
            latest,
            puts,
            copies: Arc::new(AtomicU64::new(0)),
            pending_outbound: Arc::new(Mutex::new(None)),
            peer_machine_id: Arc::new(Mutex::new(None)),
        }
    }
}

impl Default for ClipboardShared {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardShared {
    /// Called for every package carrying a `Src`, so a later announcement
    /// can address Windows directly.
    pub fn note_peer_machine_id(&self, src_id: u32) {
        if src_id != 0 && src_id != ID_ALL {
            *self.peer_machine_id.lock().unwrap() = Some(src_id);
        }
    }

    pub fn peer_machine_id(&self) -> Option<u32> {
        *self.peer_machine_id.lock().unwrap()
    }

    /// Something copied here is going to Windows: any older copy still
    /// waiting there or on its way is stale. Returns its number.
    pub fn copied(&self) -> u64 {
        self.copies.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Whether nothing was copied here since `copy`.
    pub fn is_latest_copy(&self, copy: u64) -> bool {
        self.copies.load(Ordering::SeqCst) == copy
    }

    /// Has `item`, of the latest copy, ready for when Windows asks for it.
    pub fn set_pending(&self, item: Item) {
        *self.pending_outbound.lock().unwrap() = Some((self.copies.load(Ordering::SeqCst), item));
    }

    /// What's waiting for Windows, unless something newer was copied.
    fn pending(&self) -> Option<(u64, Item)> {
        self.pending_outbound.lock().unwrap().clone().filter(|(copy, _)| self.is_latest_copy(*copy))
    }

    /// Something new was copied, here or on Windows. Returns its number,
    /// for `put_if_latest`.
    pub fn new_content(&self) -> u64 {
        self.latest.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// The number of whatever was copied last.
    pub fn latest_content(&self) -> u64 {
        self.latest.load(Ordering::SeqCst)
    }

    /// Has `put` run on the clipboard thread unless something newer than
    /// `number` was copied by then. Not on the caller's thread: that may be
    /// the one that handles input, which mustn't wait for `wl-copy`.
    fn put_if_latest(&self, number: u64, put: impl FnOnce() + Send + 'static) {
        let _ = self.puts.send((number, Box::new(put)));
    }

    /// Puts `content` from Windows on the clipboard: `bytes`, with `wl-copy
    /// args`, in a way the watcher won't take for a copy made here. Whether
    /// it worked.
    fn put_on_clipboard(&self, content: Content, args: &[&str], bytes: Vec<u8>) -> bool {
        let result = self.synced.lock().unwrap().apply(content, || wl_copy(args, bytes));
        if let Err(e) = &result {
            eprintln!("(clipboard: wl-copy failed: {e})");
        }
        result.is_ok()
    }
}

/// Runs `wl-copy args` with `bytes` as its input. It exits as soon as it has
/// them (a copy of it stays behind to serve them); one that hangs is ended.
fn wl_copy(args: &[&str], bytes: Vec<u8>) -> std::io::Result<()> {
    let mut child = Command::new("wl-copy").args(args).stdin(Stdio::piped()).spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        std::thread::spawn(move || {
            let _ = stdin.write_all(&bytes);
        });
    }
    let started = std::time::Instant::now();
    loop {
        match child.try_wait()? {
            Some(status) if status.success() => return Ok(()),
            Some(status) => return Err(std::io::Error::other(status.to_string())),
            None if started.elapsed() > Duration::from_secs(10) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(std::io::Error::other("it didn't finish within 10s"));
            }
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    }
}

/// What's on the clipboard, as the watcher reads it.
#[derive(Clone, PartialEq)]
enum Content {
    Files(Vec<PathBuf>),
    Text(String),
    /// PNG bytes.
    Image(Vec<u8>),
}

/// Something the local clipboard-watcher thread found copied here, and when
/// (so it isn't sent long after), for the client connection's send loop.
pub struct LocalCopy {
    pub at: SystemTime,
    pub event: ClipboardEvent,
}

pub enum ClipboardEvent {
    /// Encoded for Windows, and what it is for the log.
    Text { payload: Vec<u8>, summary: String },
    Files(Vec<PathBuf>),
    /// PNG bytes, small enough for the message connection.
    Image(Vec<u8>),
    /// A bigger one, as a PNG file.
    BigImage(PathBuf),
}

/// Puts text from Windows on the clipboard. Without its formatting:
/// `wl-copy` offers one type at a time, and plain text can be pasted
/// anywhere.
fn apply_incoming_clipboard_text(compressed: &[u8], shared: &ClipboardShared) {
    let text = match RichText::decode(compressed) {
        Ok(rich) => rich.text,
        Err(e) => {
            eprintln!("(clipboard: ignoring text from Windows: {e})");
            return;
        }
    };
    if shared.put_on_clipboard(Content::Text(text.clone()), &[], text.as_bytes().to_vec()) {
        println!("(clipboard: applied {} chars from Windows)", text.chars().count());
    }
}

/// What `wl-paste args` prints, if it succeeds. The app that has the
/// clipboard writes it, so one that hangs is given up on after 5s.
fn wl_paste(args: &[&str]) -> Option<Vec<u8>> {
    let mut child = Command::new("wl-paste").args(args).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = tx.send(stdout.read_to_end(&mut out).map(|_| out));
    });
    let out = rx.recv_timeout(Duration::from_secs(5));
    if out.is_err() {
        eprintln!("(clipboard: gave up reading it, the app that copied doesn't answer)");
        let _ = child.kill();
    }
    let status = child.wait().ok()?;
    out.ok()?.ok().filter(|_| status.success())
}

/// Reads the Linux clipboard's current plain-text content, if any. `wl-paste`
/// exits non-zero (empty stdout) when the clipboard is empty or holds a
/// non-text format (confirmed empirically) — both cases just mean "nothing
/// to sync right now", not an error.
fn read_local_clipboard_text() -> Option<String> {
    wl_paste(&["--no-newline", "--type", "text/plain"]).map(|out| String::from_utf8_lossy(&out).into_owned())
}

/// Reads the Linux clipboard's current `text/uri-list` content (what file
/// managers put there on copy), if any — same non-zero-exit-means-nothing
/// convention as `read_local_clipboard_text`.
fn read_local_clipboard_uri_list() -> Option<String> {
    wl_paste(&["--no-newline", "--type", "text/uri-list"]).map(|out| String::from_utf8_lossy(&out).into_owned())
}

/// Reads the Linux clipboard's current `image/png` content as raw bytes, if
/// any — same non-zero-exit-means-nothing convention as
/// `read_local_clipboard_text`, but binary-safe (no `--no-newline`, which
/// is a text-only concern; PNG bytes are used byte-for-byte as-is).
fn read_local_clipboard_image() -> Option<Vec<u8>> {
    wl_paste(&["--type", "image/png"])
}

/// Where received files get written before being placed on the clipboard —
/// mirrors the plugin's existing `~/.cache/omarchy-mwb-bridge-*` naming.
fn clipboard_files_dir() -> PathBuf {
    let home = std::env::var("HOME").expect("HOME not set");
    PathBuf::from(home).join(".cache/omarchy-mwb-bridge-files")
}

/// Puts received files on the clipboard as a `text/uri-list`, as a file
/// manager's own copy of them would be.
fn apply_incoming_files(paths: Vec<PathBuf>, shared: &ClipboardShared) {
    let uris: String = paths.iter().map(|path| format!("file://{}\n", percent_encode_path(&path.to_string_lossy()))).collect();
    let count = paths.len();
    if shared.put_on_clipboard(Content::Files(paths), &["--type", "text/uri-list"], uris.into_bytes()) {
        println!("(clipboard: {count} copied file(s) or folder(s) from Windows are on the clipboard)");
    }
}

/// Puts what Windows sent over the message connection on the clipboard
/// (`kind` is the package type it came as), in the background.
pub fn apply_small(kind: u8, bytes: Vec<u8>, shared: &ClipboardShared) {
    let for_put = shared.clone();
    shared.put_if_latest(shared.new_content(), move || match kind {
        PACKAGE_TYPE_CLIPBOARD_TEXT => apply_incoming_clipboard_text(&bytes, &for_put),
        PACKAGE_TYPE_CLIPBOARD_IMAGE => apply_incoming_clipboard_image(&bytes, &for_put),
        _ => {}
    });
}

/// Applies received clipboard-image bytes directly to the Linux clipboard
/// as `image/png` — no decoding needed, real MWB's wire payload for
/// ClipboardImage is already a plain PNG file verbatim (confirmed from
/// source: `image.Save(stream, ImageFormat.Png)` on the sending side,
/// `Image.FromStream` on receipt), unlike text there's no tag/SEP wrapper
/// or compression to undo.
fn apply_incoming_clipboard_image(png_bytes: &[u8], shared: &ClipboardShared) {
    if shared.put_on_clipboard(Content::Image(png_bytes.to_vec()), &["--type", "image/png"], png_bytes.to_vec()) {
        println!("(clipboard: applied a {}-byte image from Windows)", png_bytes.len());
    }
}

/// Waits for the clipboard to change: `wl-paste --watch` runs a command on
/// every change, so a line from that command is the signal, instead of
/// spawning up to three `wl-paste` processes every half second to look.
/// Falls back to polling every half second while it can't run, and tries
/// to start it again now and then.
struct ClipboardChanges {
    watch: Option<(std::process::Child, std::io::Lines<std::io::BufReader<std::process::ChildStdout>>)>,
    last_try: std::time::Instant,
    /// Just started, so its first line isn't a change.
    starting: bool,
}

impl ClipboardChanges {
    const POLL: Duration = Duration::from_millis(500);
    const RETRY: Duration = Duration::from_secs(30);

    fn start() -> Self {
        Self { watch: Self::spawn(), last_try: std::time::Instant::now(), starting: true }
    }

    fn spawn() -> Option<(std::process::Child, std::io::Lines<std::io::BufReader<std::process::ChildStdout>>)> {
        use std::io::BufRead;
        // `--watch` writes the new contents to the command's stdin, so the
        // command has to read it all (or the copying app's write fails) and
        // only then print the line that's the signal.
        let mut child = Command::new("wl-paste")
            .args(["--watch", "sh", "-c", "cat >/dev/null; echo"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let lines = std::io::BufReader::new(child.stdout.take()?).lines();
        Some((child, lines))
    }

    /// Waits until it's time to look at the clipboard. Whether something
    /// says it changed; otherwise it may well be as it was.
    fn wait(&mut self) -> bool {
        if self.watch.is_none() && self.last_try.elapsed() >= Self::RETRY {
            self.last_try = std::time::Instant::now();
            self.watch = Self::spawn();
            self.starting = true;
        }
        if let Some((child, lines)) = self.watch.as_mut() {
            if let Some(Ok(_)) = lines.next() {
                // The first line is for what's there when it starts.
                return !std::mem::replace(&mut self.starting, false);
            }
            eprintln!("(clipboard: `wl-paste --watch` stopped, polling instead)");
            let _ = child.kill();
            let _ = child.wait();
            self.watch = None;
        }
        std::thread::sleep(Self::POLL);
        false
    }
}

/// Omarchy -> Windows clipboard sync: looks at the Linux clipboard each
/// time it changes (see `ClipboardChanges`) and forwards new local content
/// into `clip_tx` for whichever connection is currently live to pick up and
/// send. What's on the clipboard already at startup isn't sent.
pub fn run_clipboard_watcher(clip_tx: Sender<LocalCopy>, shared: ClipboardShared) {
    // What was last found there.
    let mut last_read = read_local_clipboard();
    if let Some(content) = last_read.clone() {
        *shared.synced.lock().unwrap() = Synced::new(Some(content));
    }
    let mut changes = ClipboardChanges::start();
    loop {
        let changed = changes.wait();
        let applied = shared.synced.lock().unwrap().applied();
        let Some(content) = read_local_clipboard() else { continue };
        // Polling finds the same thing over and over, also while something
        // from Windows is about to replace it.
        if !changed && last_read.as_ref() == Some(&content) {
            continue;
        }
        {
            let mut synced = shared.synced.lock().unwrap();
            // Something from Windows replaced it while it was being read,
            // which is a change of its own to look at.
            if synced.applied() != applied {
                continue;
            }
            last_read = Some(content.clone());
            if !synced.is_new(content.clone()) {
                continue;
            }
        }
        shared.new_content();
        let event = match content {
            Content::Files(paths) => ClipboardEvent::Files(paths),
            Content::Text(text) => {
                let encoded = RichText::plain(text).encode();
                ClipboardEvent::Text { payload: encoded.payload, summary: encoded.summary }
            }
            Content::Image(bytes) if bytes.len() < MAX_SMALL_PATH_SIZE => ClipboardEvent::Image(bytes),
            Content::Image(bytes) => {
                match write_outbound_image(&bytes) {
                    Ok(path) => ClipboardEvent::BigImage(path),
                    Err(e) => {
                        eprintln!("(clipboard: couldn't save a big image to send: {e})");
                        continue;
                    }
                }
            }
        };
        let _ = clip_tx.send(LocalCopy { at: SystemTime::now(), event });
    }
}

/// Saves a big image for Windows to fetch, under a new name each time: an
/// earlier one may still be on its way. Old ones are deleted.
fn write_outbound_image(png: &[u8]) -> std::io::Result<PathBuf> {
    let dir = clipboard_files_dir().join("outbound-images");
    std::fs::create_dir_all(&dir)?;
    prune_older_than(&dir, Duration::from_secs(3600));
    let path = dir.join(format!("{}.png", millis_now()));
    std::fs::write(&path, png)?;
    Ok(path)
}

/// What's on the clipboard now that could go to Windows: files first (if a
/// copy happens to offer both `text/uri-list` and `text/plain`), then text,
/// as real MWB does, unless it's only a URL next to an image (see
/// `text_wins_over_image`), then an image.
fn read_local_clipboard() -> Option<Content> {
    let files = read_local_clipboard_uri_list().map(|list| parse_uri_list(&list)).unwrap_or_default();
    if !files.is_empty() {
        return Some(Content::Files(files));
    }
    let text = read_local_clipboard_text();
    if !text.as_deref().is_some_and(text_wins_over_image)
        && let Some(png) = read_local_clipboard_image()
    {
        return Some(Content::Image(png));
    }
    text.map(Content::Text)
}

/// Fetches what Windows just announced (a `Clipboard` beat) and puts it on
/// the clipboard once it's all here. `number` is from `new_content`.
pub fn pull_from_windows(cfg: &Config, peer_addr: Option<SocketAddr>, shared: &ClipboardShared, number: u64) -> std::io::Result<()> {
    let mut pull = big_path::open_pull(cfg, peer_addr, POST_ACTION_OTHER)?;
    let (size, name) = (pull.size, pull.name.clone());

    if name == BIG_PATH_IMAGE_NAME || name == BIG_PATH_TEXT_NAME {
        let mut body = Vec::with_capacity(size);
        pull.read_body_into(&mut body)?;
        println!("[file-pull] Received big clipboard {name} ({size} bytes) from Windows.");
        let shared_for_put = shared.clone();
        shared.put_if_latest(number, move || {
            if name == BIG_PATH_IMAGE_NAME {
                apply_incoming_clipboard_image(&body, &shared_for_put);
            } else {
                apply_incoming_clipboard_text(&body, &shared_for_put);
            }
        });
        return Ok(());
    }

    // A file goes straight to disk as it arrives, not through memory, into
    // a folder of its own: another pull of the same name may be going on.
    let dir = new_copy_dir(number);
    std::fs::create_dir_all(&dir)?;
    let dest = dir.join(safe_file_name(&name));
    let written = std::fs::File::create(&dest).and_then(|mut file| pull.read_body_into(&mut file));
    if let Err(e) = written {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(e);
    }
    println!("[file-pull] Received {size} bytes from Windows -> {}", dest.display());
    let shared_for_put = shared.clone();
    shared.put_if_latest(number, move || apply_incoming_files(vec![dest], &shared_for_put));
    Ok(())
}

/// Files copied on Windows, offered by the companion: fetches them all on a
/// thread of its own, then puts them on the clipboard.
pub fn receive_companion_copy(link: &Arc<Link>, offer: Offer, shared: &ClipboardShared) {
    let number = shared.new_content();
    let (link, shared) = (link.clone(), shared.clone());
    std::thread::spawn(move || match link.fetch_files(&offer, &new_copy_dir(number)) {
        Ok(paths) => {
            let shared_for_put = shared.clone();
            shared.put_if_latest(number, move || apply_incoming_files(paths, &shared_for_put));
        }
        Err(e) if proto::is_cancelled(&e) => {}
        Err(e) => eprintln!("[companion] Fetching files copied on Windows failed: {e}"),
    });
}

/// Where the files of copy `number` from Windows go. Ones older than a day
/// are deleted.
fn new_copy_dir(number: u64) -> PathBuf {
    let copies = clipboard_files_dir().join("copies");
    prune_older_than(&copies, Duration::from_secs(24 * 3600));
    copies.join(format!("{}-{number}", millis_now()))
}

fn millis_now() -> u128 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_millis()
}

fn prune_older_than(dir: &Path, age: Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if meta.modified().ok().and_then(|t| t.elapsed().ok()).is_some_and(|old| old > age) {
            let _ = if meta.is_dir() { std::fs::remove_dir_all(entry.path()) } else { std::fs::remove_file(entry.path()) };
        }
    }
}

/// Answers Windows' ClipboardAsk: pushes the file or big image that was
/// announced to its clipboard-server port. This is how Windows fetches
/// anything big from a bridge.
pub fn push_to_windows(cfg: &Config, peer_addr: Option<SocketAddr>, post_action: u32, shared: &ClipboardShared) -> std::io::Result<()> {
    // Connecting with nothing to send would leave Windows saving an empty
    // file, so it gets no answer then.
    let Some((copy, item)) = shared.pending() else {
        println!("[big-send] Windows asked for something copied here, but nothing is waiting, or something newer was copied.");
        return Ok(());
    };
    big_path::push_all(cfg, big_path::windows_clipboard_addr(cfg, peer_addr)?, post_action, &[item], &|| shared.is_latest_copy(copy));
    Ok(())
}

/// Listens on the clipboard-server port for Windows connecting in to pull
/// whatever's pending. `active` is the PC currently connected to.
pub fn run_file_server_listener(active: Arc<Mutex<Config>>, shared: ClipboardShared) {
    let listener = match TcpListener::bind(("0.0.0.0", FILE_LISTEN_PORT)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[file-serve] Failed to bind :{FILE_LISTEN_PORT}: {e}");
            return;
        }
    };
    println!("[file-serve] Listening on :{FILE_LISTEN_PORT} for file pulls.");

    for conn in listener.incoming() {
        match conn {
            Ok(stream) => {
                println!("[file-serve] Accepted connection from {:?}", stream.peer_addr());
                let _ = stream.set_read_timeout(Some(Duration::from_secs(300)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(300)));
                let cfg = active.lock().unwrap().clone();
                let shared = shared.clone();
                std::thread::spawn(move || {
                    if let Err(e) = big_path::serve(stream, &cfg, || shared.pending().map(|(_, item)| item)) {
                        eprintln!("[file-serve] Session ended: {e}");
                    }
                });
            }
            Err(e) => eprintln!("[file-serve] Accept error: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_latest_copy_waits_for_windows() {
        let shared = ClipboardShared::new();
        assert!(shared.pending().is_none());
        let first = shared.copied();
        shared.set_pending(big_path::file_item(Path::new("/a/image.txt")));
        assert_eq!(shared.pending(), Some((first, (PathBuf::from("/a/image.txt"), "/image.txt".into()))));
        assert!(shared.is_latest_copy(first));
        // Text copied after it, say: the file mustn't replace that.
        shared.copied();
        assert!(shared.pending().is_none() && !shared.is_latest_copy(first));
    }

    #[test]
    fn something_that_arrives_late_doesnt_replace_a_newer_copy() {
        let shared = ClipboardShared::new();
        let (tx, rx) = mpsc::channel();
        let (slow, quick) = (shared.new_content(), shared.new_content());
        for (number, what) in [(quick, "quick"), (slow, "slow")] {
            let tx = tx.clone();
            shared.put_if_latest(number, move || tx.send(what).unwrap());
        }
        drop(tx);
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok("quick"));
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
    }

    #[test]
    fn old_received_files_are_cleaned_up() {
        let dir = std::env::temp_dir().join(format!("mwb-linux-prune-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("copy")).unwrap();
        std::fs::write(dir.join("copy/a.txt"), b"a").unwrap();
        std::fs::write(dir.join("image.png"), b"b").unwrap();
        prune_older_than(&dir, Duration::from_secs(60));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        std::thread::sleep(Duration::from_millis(20));
        prune_older_than(&dir, Duration::from_millis(1));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
