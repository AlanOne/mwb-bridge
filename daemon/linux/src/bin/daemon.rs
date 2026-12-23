// The real persistent daemon: holds a long-lived connection to Mouse
// Without Borders' message server, reconnecting automatically on drop, and
// feeds decoded Mouse/Keyboard packets into the Wayland injector. See
// PROTOCOL.md for the wire protocol this implements.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use flate2::read::DeflateDecoder;
use mwb_omarchy_bridge::wayland_input::WaylandInput;
use mwb_protocol::channel::{Channel, Purpose, Role};
use mwb_protocol::clipboard_sync::{too_old_to_send, Synced};
use mwb_protocol::config::{self, Config};
use mwb_protocol::mwb_protocol::*;
use mwb_protocol::vk_keycode::vk_to_evdev;
use rand::RngExt;

// Same message-server port MWB uses on every machine (BASE_PORT + 1). We
// listen here too so Windows' own outbound connection back to us (it
// expects a symmetric pair of sockets, one per direction, same as between
// two real MWB installs) succeeds instead of timing out — cosmetic only,
// since real Mouse/Keyboard forwarding already works over the connection we
// initiate; this side only needs to complete the handshake and stay open.
const LISTEN_PORT: u16 = 15101;
// The separate "clipboard server" port (BASE_PORT) that file bytes travel
// over — a distinct TCP connection from the message server above, opened
// on demand in whichever direction a file transfer is actually happening.
const FILE_LISTEN_PORT: u16 = 15100;

// How long any single read or write may block before we give up on a
// connection. Without this, a connection that goes silently dead (no RST,
// no FIN — the peer just stops responding, e.g. the Windows PC sleeping,
// a Wi-Fi hiccup, a NAT table eviction) hangs the blocking read forever
// with no error to trigger the existing reconnect loop — confirmed this
// happening live: the main thread sat blocked in a plain socket read
// (`wait_woken` in /proc/<pid>/task/*/status) for 3+ hours after Windows
// simply stopped sending anything, no crash, no reconnect attempt, control
// just silently stopped working. A timed-out read/write returns a normal
// I/O error, which every caller already propagates via `?` into the
// existing "log it, sleep 3s, reconnect" handling — no new error handling
// needed, just making sure a stall can't block forever in the first place.
//
// Originally 30s, raised to 5 minutes after confirming *that* value was
// too aggressive: real MWB apparently doesn't keep an idle connection
// "hot" with any periodic keepalive-style packet independent of actual
// activity — confirmed live, a genuinely healthy connection with nobody
// touching the Windows mouse/keyboard went quiet for 30-70s at a time,
// repeatedly, causing an unwanted reconnect (and a few seconds of KVM
// downtime) roughly every minute during normal idle use. 5 minutes still
// recovers *far* faster than the original no-timeout-at-all hang, while
// being generous enough to essentially never fire during legitimate idle
// gaps between actual use.
const SOCKET_TIMEOUT: Duration = Duration::from_secs(300);

fn set_socket_timeouts(stream: &TcpStream) {
    let _ = stream.set_read_timeout(Some(SOCKET_TIMEOUT));
    let _ = stream.set_write_timeout(Some(SOCKET_TIMEOUT));
}

// Mouse/keyboard decoding (WM_* flag handling, VK translation, repeat-key
// dedup, the lock-combo detector, scroll-unit conversion) lives in
// `mwb_protocol::input_handling`, shared verbatim with the macOS daemon —
// see that module's doc comment. `WaylandInput`'s `InputSink` impl (in
// wayland_input.rs) is this platform's only actual divergence.
use mwb_protocol::input_handling::{handle_keyboard, handle_mouse, release_keys, KeyboardState, LockComboDetector, MouseState, ScreenEdge, LLKHF_UP};

/// Shared state between the client connection's receive loop, the file-
/// server listener (port 15100), and the local clipboard-watcher thread —
/// bundled together since nearly every clipboard-related function needs at
/// least one of these. Cloning is just cloning the inner `Arc`s.
#[derive(Clone)]
struct ClipboardShared {
    // What the watcher doesn't send (back) to Windows.
    synced: Arc<Mutex<Synced<Content>>>,
    // Counts everything that's new on either side's clipboard, so something
    // big that takes a while to arrive doesn't land over a newer copy.
    latest: Arc<AtomicU64>,
    // To the clipboard thread, which puts everything from Windows on the
    // clipboard, in order (see `put_if_latest`).
    puts: Sender<(u64, Put)>,
    // What's currently available to serve when Windows connects to our
    // file-server listener (big-path only — small-path file/image sync
    // sends inline and never touches this) — set when the local clipboard
    // watcher detects new local big-path content, read by that listener.
    pending_outbound: Arc<Mutex<Option<PendingOutbound>>>,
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
    fn new() -> Self {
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
            pending_outbound: Arc::new(Mutex::new(None)),
            peer_machine_id: Arc::new(Mutex::new(None)),
        }
    }
}

impl ClipboardShared {
    /// Something new was copied, here or on Windows. Returns its number,
    /// for `put_if_latest`.
    fn new_content(&self) -> u64 {
        self.latest.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Has `put` run on the clipboard thread unless something newer than
    /// `number` was copied by then. Not on the caller's thread: that may be
    /// the one that handles input, which mustn't wait for `wl-copy`.
    fn put_if_latest(&self, number: u64, put: impl FnOnce() + Send + 'static) {
        let _ = self.puts.send((number, Box::new(put)));
    }

    /// Puts `content` from Windows on the clipboard: `bytes`, with `wl-copy
    /// args`. Tells the watcher first (`Synced`), so it doesn't bounce it
    /// right back to Windows as if it had been copied here. Whether it
    /// worked.
    fn put_on_clipboard(&self, content: Content, args: &[&str], bytes: Vec<u8>) -> bool {
        self.synced.lock().unwrap().applying(content);
        match wl_copy(args, bytes) {
            Ok(()) => true,
            Err(e) => {
                self.synced.lock().unwrap().not_applied();
                eprintln!("(clipboard: wl-copy failed: {e})");
                false
            }
        }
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
    File(PathBuf),
    Text(String),
    /// PNG bytes.
    Image(Vec<u8>),
}

/// A local file on disk ready to serve over the big-path clipboard-server
/// connection — either a real file (served under its own name) or a
/// clipboard image over the small-path size threshold (written to a temp
/// file, served under the literal `BIG_PATH_IMAGE_NAME` tag real MWB uses
/// for this case instead of a filename).
#[derive(Clone)]
enum PendingOutbound {
    File(PathBuf),
    Image(PathBuf),
}

/// Something the local clipboard-watcher thread found copied here, and when
/// (so it isn't sent long after), for the client connection's send loop.
struct LocalCopy {
    at: SystemTime,
    event: ClipboardEvent,
}

enum ClipboardEvent {
    Text(String),
    File(PathBuf),
    Image(Vec<u8>),
    BigImage(PathBuf),
}

/// Windows -> Omarchy clipboard sync, small-path text only (real MWB's
/// "big path", for clipboard payloads over ~1MB or files, uses an entirely
/// separate socket/framing on port 15100 — not implemented here). Windows'
/// side reverses the same recipe to send: build "TXT" + text (+ "RTF"/"HTM"
/// + content) + SEP, UTF-16LE-encode, then raw-DEFLATE-compress (no zlib/
/// gzip wrapper) before chunking into 48-byte pieces — see PROTOCOL.md.
/// We only care about the "TXT" fragment; RTF/HTM (if present) are ignored.
fn apply_incoming_clipboard_text(compressed: &[u8], shared: &ClipboardShared) {
    let mut inflated = Vec::new();
    if let Err(e) = DeflateDecoder::new(compressed).read_to_end(&mut inflated) {
        eprintln!("(clipboard: failed to inflate incoming text, ignoring: {e})");
        return;
    }
    let utf16: Vec<u16> = inflated.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect();
    let decoded = String::from_utf16_lossy(&utf16);

    let Some(text) = decoded.split(CLIPBOARD_SEP).find_map(|frag| frag.strip_prefix("TXT")) else {
        eprintln!("(clipboard: no TXT fragment in incoming data, ignoring)");
        return;
    };

    if shared.put_on_clipboard(Content::Text(text.to_string()), &[], text.as_bytes().to_vec()) {
        println!("(clipboard: applied {} chars from Windows)", text.chars().count());
    }
}

/// Reads the Linux clipboard's current plain-text content, if any. `wl-paste`
/// exits non-zero (empty stdout) when the clipboard is empty or holds a
/// non-text format (confirmed empirically) — both cases just mean "nothing
/// to sync right now", not an error.
fn read_local_clipboard_text() -> Option<String> {
    let output = Command::new("wl-paste").args(["--no-newline", "--type", "text/plain"]).output().ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Reads the Linux clipboard's current `text/uri-list` content (what file
/// managers put there on copy), if any — same non-zero-exit-means-nothing
/// convention as `read_local_clipboard_text`.
fn read_local_clipboard_uri_list() -> Option<String> {
    let output = Command::new("wl-paste").args(["--no-newline", "--type", "text/uri-list"]).output().ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Reads the Linux clipboard's current `image/png` content as raw bytes, if
/// any — same non-zero-exit-means-nothing convention as
/// `read_local_clipboard_text`, but binary-safe (no `--no-newline`, which
/// is a text-only concern; PNG bytes are used byte-for-byte as-is).
fn read_local_clipboard_image() -> Option<Vec<u8>> {
    let output = Command::new("wl-paste").args(["--type", "image/png"]).output().ok()?;
    output.status.success().then_some(output.stdout)
}

/// Decodes `%XX` percent-escapes in a `file://` URI's path portion back
/// into raw bytes (interpreted as UTF-8) — just enough of RFC 3986 for
/// local file paths, not a general-purpose URI decoder.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(byte) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The inverse of `percent_decode`, for building a `file://` URI to hand to
/// `wl-copy` — percent-encodes everything outside RFC 3986's unreserved set
/// (letters/digits/`-_.~/`), which covers spaces and non-ASCII filenames.
fn percent_encode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for b in path.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Parses a `text/uri-list` blob (one URI per line, `#`-prefixed lines are
/// comments — RFC 2483) and returns the first `file://` entry's local path,
/// percent-decoded. Real MWB's own file transfer only ever handles one file
/// per send anyway (see PROTOCOL.md), so a multi-file selection here just
/// takes the first and silently drops the rest, matching that limitation
/// rather than trying to exceed it.
fn parse_first_file_uri(uri_list: &str) -> Option<PathBuf> {
    uri_list
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .and_then(|line| line.strip_prefix("file://"))
        .map(|path| PathBuf::from(percent_decode(path)))
}

/// Where received files get written before being placed on the clipboard —
/// mirrors the plugin's existing `~/.cache/omarchy-mwb-bridge-*` naming.
fn clipboard_files_dir() -> PathBuf {
    let home = std::env::var("HOME").expect("HOME not set");
    PathBuf::from(home).join(".cache/omarchy-mwb-bridge-files")
}

/// Strips the `:port` suffix from `windows_ip` (stored as `"host:15101"`)
/// to get the bare host for connecting to Windows' *other* port, 15100.
fn windows_clipboard_host(windows_ip: &str) -> &str {
    windows_ip.rsplit_once(':').map(|(host, _)| host).unwrap_or(windows_ip)
}

/// Returns `addr` with its port changed, preserving an IPv6 address's scope
/// ID and flow info if present. Plain `SocketAddr::new(addr.ip(), port)`
/// silently drops the scope ID — fine for a global IPv6/IPv4 address, but
/// breaks a link-local one (`fe80::...`), which needs it to be routable at
/// all. Confirmed live: a file-pull connection failed with "Invalid
/// argument" (EINVAL) after reconstructing a link-local peer address this
/// way — this network happened to route the message-server connection over
/// global IPv6 in most tests, masking the bug until it didn't.
fn with_port(addr: std::net::SocketAddr, port: u16) -> std::net::SocketAddr {
    match addr {
        std::net::SocketAddr::V4(v4) => std::net::SocketAddr::new((*v4.ip()).into(), port),
        std::net::SocketAddr::V6(v6) => {
            std::net::SocketAddr::V6(std::net::SocketAddrV6::new(*v6.ip(), port, v6.flowinfo(), v6.scope_id()))
        }
    }
}

/// Extracts the filename from a full **Windows** path (e.g.
/// `C:\Users\Alan\Downloads\file.txt`), which the file-transfer header's
/// `name` field always is for a normal file copy. `std::path::Path` isn't
/// safe for this on Linux — it only recognizes `/` as a separator on this
/// platform, so `Path::new(windows_path).file_name()` returns the *entire*
/// backslash-laden string as one component (confirmed live: a received
/// file landed named literally `C:\Users\Alan\Downloads\copytest.txt`).
fn windows_basename(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// Applies a received file to the Linux clipboard as a `text/uri-list`
/// entry (the standard GTK/Wayland equivalent of Windows' `CF_HDROP`).
fn apply_incoming_clipboard_file(dest: &Path, shared: &ClipboardShared) {
    let uri = format!("file://{}\n", percent_encode_path(&dest.to_string_lossy()));
    shared.put_on_clipboard(Content::File(dest.to_path_buf()), &["--type", "text/uri-list"], uri.into_bytes());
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

/// Locks this machine's session in response to Windows' own lock-both-
/// machines double-tap (see `LockComboDetector`) — `omarchy-system-lock`
/// is the same command Omarchy's own idle-service uses for its own
/// timeout-triggered lock (`Service.qml`'s `lockSystem()`), so this landing
/// as a fresh press of it needs no special-casing on the Omarchy side.
fn lock_local_machine() {
    println!("[client] Windows' lock-both-machines combo detected — locking this machine too.");
    match Command::new("omarchy-system-lock").spawn() {
        // Waited for on a thread of its own: the locker stays up until the
        // screen is unlocked, and waiting here would stop the input loop
        // reading Windows' packages all that time.
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(e) => eprintln!("(lock: failed to launch omarchy-system-lock: {e})"),
    }
}

/// For MWB's Awake package (about once a minute while someone uses
/// Windows): holds a systemd idle inhibitor for the next 90 seconds, which
/// Hyprland's idle daemon (hypridle) honors by default, so the screen
/// doesn't blank or lock while the user works on Windows. Nothing moves,
/// unlike real MWB's mouse jiggle, which would fight relative mode's
/// tracked cursor and a held drag. A locked session (hyprlock running) is
/// left alone, so its screen can still go dark. The previous inhibitor is
/// replaced, after the new one has started, so there's no gap.
fn keep_idle_off(current: &mut IdleInhibitor) {
    let current = &mut current.0;
    let locked = Command::new("pgrep").args(["-x", "hyprlock"]).stdout(Stdio::null()).status().is_ok_and(|s| s.success());
    if locked {
        // One still held from before the lock would keep it lit.
        if let Some(mut old) = current.take() {
            let _ = old.kill();
            let _ = old.wait();
        }
        return;
    }
    let started = Command::new("systemd-inhibit")
        .args(["--what=idle", "--who=MWB bridge", "--why=Someone is using Windows", "--mode=block", "sleep", "90"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match started {
        Ok(child) => {
            if let Some(mut old) = current.replace(child) {
                let _ = old.kill();
                let _ = old.wait();
            }
        }
        Err(e) => eprintln!("(awake: couldn't start systemd-inhibit: {e})"),
    }
    // Reap one that ran out on its own meanwhile.
    if let Some(child) = current.as_mut()
        && child.try_wait().ok().flatten().is_some()
    {
        *current = None;
    }
}

/// The `systemd-inhibit` that `keep_idle_off` holds, if any: ended (and
/// reaped) when the session ends, so it neither outlives the connection
/// nor stays behind as a zombie.
#[derive(Default)]
struct IdleInhibitor(Option<std::process::Child>);

impl Drop for IdleInhibitor {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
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
fn run_clipboard_watcher(clip_tx: Sender<LocalCopy>, shared: ClipboardShared) {
    let mut last_read = read_local_clipboard();
    if let Some(content) = last_read.clone() {
        *shared.synced.lock().unwrap() = Synced::new(Some(content));
    }
    let mut changes = ClipboardChanges::start();
    loop {
        let changed = changes.wait();
        let Some(content) = read_local_clipboard() else { continue };
        // Polling finds the same thing over and over, also while something
        // from Windows is about to replace it.
        if !changed && last_read.as_ref() == Some(&content) {
            continue;
        }
        last_read = Some(content.clone());
        if !shared.synced.lock().unwrap().is_new(content.clone()) {
            continue;
        }
        shared.new_content();
        let event = match content {
            Content::File(path) => ClipboardEvent::File(path),
            Content::Text(text) => ClipboardEvent::Text(text),
            Content::Image(bytes) if bytes.len() < MAX_SMALL_PATH_SIZE => ClipboardEvent::Image(bytes),
            Content::Image(bytes) => {
                // Big-path: write to a fixed temp file (only ever one
                // pending outbound image at a time) and let the existing
                // file-transfer machinery serve it, tagged as an image
                // rather than a real filename.
                let dir = clipboard_files_dir();
                let path = dir.join("outbound-image.png");
                if let Err(e) = std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&path, &bytes)) {
                    eprintln!("(clipboard: couldn't save a big image to send: {e})");
                    continue;
                }
                ClipboardEvent::BigImage(path)
            }
        };
        let _ = clip_tx.send(LocalCopy { at: SystemTime::now(), event });
    }
}

/// What's on the clipboard now that could go to Windows: a file first (if a
/// copy happens to offer both `text/uri-list` and `text/plain`), then text,
/// as real MWB does, unless it's only a URL next to an image (see
/// `text_wins_over_image`), then an image.
fn read_local_clipboard() -> Option<Content> {
    if let Some(path) = read_local_clipboard_uri_list().as_deref().and_then(parse_first_file_uri) {
        return Some(Content::File(path));
    }
    let text = read_local_clipboard_text();
    if !text.as_deref().is_some_and(text_wins_over_image)
        && let Some(png) = read_local_clipboard_image()
    {
        return Some(Content::Image(png));
    }
    text.map(Content::Text)
}

/// Announces big-path content (a file or a big clipboard image) to the
/// peer: the `Clipboard` beat, then — if we've learned the peer's machine
/// ID from something it's sent us already — a follow-up `MachineSwitched`
/// package addressed directly to it. Real MWB's own auto-pull is gated on
/// `MachineSwitched`, not the beat alone (see PROTOCOL.md); without this
/// follow-up, a real PowerToys install never actually connects to fetch
/// what we've announced.
///
/// **Both packages need a genuinely fresh, never-before-used `Id`, not
/// just one that's unique within this connection.** Windows' own receive
/// dispatcher (`Receiver.PreProcess`) keeps a 50-slot ring buffer of
/// recently-seen `Id` values that persists for the life of the Windows
/// process, silently dropping (no log, no error, switch statement never
/// runs) any repeat — every package type is subject to this *except*
/// `ClipboardText`/`ClipboardImage`/`Handshake`/`HandshakeAck`, which are
/// explicitly exempted. `Clipboard`/`MachineSwitched` are not exempted.
/// Confirmed live: a per-connection counter starting at a fixed value
/// resends the exact same `Id` on every reconnect, which Windows
/// remembers forever (nothing else ever evicts those two slots since nothing
/// else non-exempt is ever sent) — every attempt after the first was
/// silently deduped this way. Random IDs make a repeat astronomically
/// unlikely regardless of how many times this daemon restarts.
fn announce_big_path(
    stream: &mut TcpStream,
    channel: &mut Channel,
    magic_number: u32,
    src_id: u32,
    peer_machine_id: Option<u32>,
) -> std::io::Result<()> {
    let mut beat = build_clipboard_beat(rand::rng().random(), src_id);
    channel.send_package(stream, magic_number, &mut beat)?;

    if let Some(des_id) = peer_machine_id {
        // Mirror the exact real sequence captured live from Windows'
        // own Ctrl+Alt+F1-style switch: HideMouse immediately before
        // MachineSwitched, both addressed to the newly-active machine —
        // not just the isolated MachineSwitched case-block in source.
        let mut hide = build_hide_mouse(rand::rng().random(), src_id, des_id);
        channel.send_package(stream, magic_number, &mut hide)?;

        let mut switched = build_machine_switched(rand::rng().random(), src_id, des_id);
        channel.send_package(stream, magic_number, &mut switched)?;
    } else {
        eprintln!("(clipboard: haven't learned the peer's machine ID yet, skipping MachineSwitched — beat sent alone, may not trigger a real pull)");
    }
    Ok(())
}

/// Announces this machine, once per connection (see Config::self_register).
fn announce_self(stream: &mut TcpStream, channel: &mut Channel, magic_number: u32, cfg: &Config, next_id: &mut u32) -> std::io::Result<()> {
    match build_heartbeat(*next_id, cfg.machine_id, &cfg.machine_name) {
        Ok(mut hb) => {
            *next_id = next_id.wrapping_add(1);
            channel.send_package(stream, magic_number, &mut hb)?;
            println!("[client] Announced this machine to Windows (self_register is on).");
        }
        Err(why) => println!("[client] Not announcing this machine to Windows: {why}."),
    }
    Ok(())
}

/// Runs one connection's lifecycle over an already-connected/accepted
/// stream: prime, handshake, then receive forever until the socket errors or
/// closes. Shared by both the outbound client connection (which injects
/// decoded Mouse/Keyboard into Wayland, `wl = Some(..)`) and the inbound
/// listener side (which only completes the protocol so Windows sees a
/// healthy reverse connection, `wl = None` — nothing it sends there needs
/// forwarding anywhere). Returns (normally via `?`) on any I/O error so the
/// caller can reconnect/re-accept.
///
/// `clipboard_rx` is only `Some` on the client role — outbound clipboard
/// sync happens over the one connection real forwarding already runs over,
/// not the cosmetic reverse-listener one, so there's no ambiguity about
/// which of our two sockets a locally-detected clipboard change goes out
/// on. Incoming clipboard (applying Windows' clipboard here) is handled
/// regardless of role, since either connection could plausibly carry it.
fn run_session(
    mut stream: TcpStream,
    mut wl: Option<&mut WaylandInput>,
    role: &str,
    cfg: &Config,
    clipboard_rx: Option<&Receiver<LocalCopy>>,
    shared: &ClipboardShared,
) -> std::io::Result<()> {
    // A peer that vanished is noticed within about half a minute, on the
    // reverse leg as well as ours.
    if let Err(e) = mwb_protocol::net::keep_session_alive(&stream) {
        eprintln!("[{role}] Couldn't turn on TCP keepalive: {e}");
    }
    let magic_number = get_24bit_hash(&cfg.security_key);
    let side = if role == "client" { Role::Client } else { Role::Server };
    let mut channel = Channel::open(&mut stream, &cfg.security_key, side, Purpose::Messages)?;

    let our_machine1_4: [u32; 4] = {
        let mut r = rand::rng();
        [r.random(), r.random(), r.random(), r.random()]
    };
    let mut handshake = build_handshake(1, cfg.machine_id, our_machine1_4, &cfg.machine_name);
    // v0.103+ takes exactly one, and drops the connection on another.
    let handshakes = if channel.peer_is_proven() { 1 } else { 10 };
    for _ in 0..handshakes {
        channel.send_package(&mut stream, magic_number, &mut handshake)?;
    }
    let our_flipped: [u32; 4] = our_machine1_4.map(|v| !v);
    println!("[{role}] Handshake sent ({} protocol), entering receive loop.", channel.version_name());

    // Repeat-key dedup (Windows forwards its own OS-level auto-repeat
    // keydowns for a held key; only the actual press/release transition
    // should forward, or it compounds with Hyprland's own repeat timer —
    // see `mwb_protocol::input_handling::handle_keyboard`'s doc comment)
    // and modifier tracking both live in `KeyboardState` now.
    let mut kb_state = KeyboardState::new();
    let mut mouse_state = MouseState::new(cfg.windows_side.as_deref().and_then(ScreenEdge::parse), cfg.neighbor_edges());
    let mut lock_combo = LockComboDetector::new();
    let mut hi_count = 0u64;
    let mut clipboard_buf: Vec<u8> = Vec::new();
    let mut clipboard_kind: Option<u8> = None;
    // Must stay unique across reconnects, not just within this connection
    // (see initial_package_id and build_clipboard_text_packages).
    let mut next_clip_id: u32 = initial_package_id();
    let mut authenticated = false;
    // The idle inhibitor `keep_idle_off` holds, if any.
    let mut idle_inhibitor = IdleInhibitor::default();
    let mut ignored_before_handshake = false;
    let mut last_data = std::time::Instant::now();

    loop {
        // Not before the handshake is done: what's copied here is only for
        // a PC that proved it has the key.
        if authenticated && let Some(rx) = clipboard_rx {
            let mut latest = None;
            while let Ok(copy) = rx.try_recv() {
                latest = Some(copy); // coalesce rapid successive changes to the last one
            }
            if latest.as_ref().is_some_and(|c| too_old_to_send(c.at)) {
                println!("[{role}] Not sending what was copied here while disconnected: that was a while ago.");
                latest = None;
            }
            match latest.map(|c| c.event) {
                Some(ClipboardEvent::Text(text)) => {
                    let packages = build_clipboard_text_packages(&mut next_clip_id, cfg.machine_id, &text);
                    channel.send_packages(&mut stream, magic_number, packages)?;
                    println!("[{role}] Sent clipboard text ({} chars) to peer.", text.chars().count());
                }
                Some(ClipboardEvent::Image(png_bytes)) => {
                    let len = png_bytes.len();
                    let packages = build_clipboard_image_packages(&mut next_clip_id, cfg.machine_id, &png_bytes);
                    channel.send_packages(&mut stream, magic_number, packages)?;
                    println!("[{role}] Sent clipboard image ({len} bytes) to peer.");
                }
                Some(ClipboardEvent::File(path)) => {
                    let name = path.display();
                    *shared.pending_outbound.lock().unwrap() = Some(PendingOutbound::File(path.clone()));
                    announce_big_path(&mut stream, &mut channel, magic_number, cfg.machine_id, *shared.peer_machine_id.lock().unwrap())?;
                    println!(
                        "[{role}] Announced file {name} to peer (served if/when it connects to pull it)."
                    );
                }
                Some(ClipboardEvent::BigImage(path)) => {
                    *shared.pending_outbound.lock().unwrap() = Some(PendingOutbound::Image(path));
                    announce_big_path(&mut stream, &mut channel, magic_number, cfg.machine_id, *shared.peer_machine_id.lock().unwrap())?;
                    println!(
                        "[{role}] Announced a big clipboard image to peer (served if/when it connects to pull it)."
                    );
                }
                None => {}
            }
        }

        // Wake up at least this often even when Windows sends nothing (an
        // inactive machine gets a heartbeat only every few minutes), so a
        // copy made here isn't left waiting for the next package. A dead
        // peer is caught by TCP keepalive (set above), which makes the
        // socket readable with an error, or else by nothing arriving for
        // SOCKET_TIMEOUT.
        if !channel.has_unread() && !mwb_protocol::net::wait_for_package(&stream, Duration::from_millis(50), &mut last_data, SOCKET_TIMEOUT)? {
            continue;
        }
        let mut full = vec![0u8; PACKAGE_SIZE];
        channel.receive(&mut stream, &mut full)?;
        let package_type = full[0];
        let valid = validate_and_clean_recv_buf(&mut full, magic_number);
        if is_big_package(package_type) {
            full.resize(PACKAGE_SIZE_EX, 0);
            channel.receive(&mut stream, &mut full[PACKAGE_SIZE..])?;
        }
        if !valid {
            continue;
        }
        // Nothing but the handshake counts until the peer has answered our
        // challenge (or, on v0.103+, said who it is): a replayed or redirected stream must not inject input.
        if !authenticated && !matches!(package_type, PACKAGE_TYPE_HANDSHAKE | PACKAGE_TYPE_HANDSHAKE_ACK) {
            if !ignored_before_handshake {
                println!("[{role}] Ignoring packages until the peer answers the handshake challenge.");
                ignored_before_handshake = true;
            }
            continue;
        }
        let src_id = unpack_u32_le(&full, 8);
        if src_id != 0 && src_id != ID_ALL {
            *shared.peer_machine_id.lock().unwrap() = Some(src_id);
        }

        match package_type {
            // On v0.103+ this only says who the peer is: it has already
            // proven the key, and an ack would end the connection.
            PACKAGE_TYPE_HANDSHAKE if channel.peer_is_proven() => {
                println!("[{role}] The peer identified itself.");
                if !authenticated && cfg.self_register && role == "client" {
                    announce_self(&mut stream, &mut channel, magic_number, cfg, &mut next_clip_id)?;
                }
                authenticated = true;
                if role == "client" {
                    let peer = String::from_utf8_lossy(&full[32..64]).trim_end().to_string();
                    config::write_status(true, &peer, "Connected");
                }
            }
            PACKAGE_TYPE_HANDSHAKE => {
                println!("[{role}] Replying to peer's Handshake with HandshakeAck.");
                let mut ack = build_handshake_ack(&full, cfg.machine_id, &cfg.machine_name);
                channel.send_package(&mut stream, magic_number, &mut ack)?;
            }
            PACKAGE_TYPE_HANDSHAKE_ACK => {
                let m1 = unpack_u32_le(&full, 16);
                let m2 = unpack_u32_le(&full, 20);
                let m3 = unpack_u32_le(&full, 24);
                let m4 = unpack_u32_le(&full, 28);
                let matched = m1 == our_flipped[0] && m2 == our_flipped[1] && m3 == our_flipped[2] && m4 == our_flipped[3];
                if matched && !authenticated && cfg.self_register && role == "client" {
                    announce_self(&mut stream, &mut channel, magic_number, cfg, &mut next_clip_id)?;
                }
                authenticated |= matched;
                println!("[{role}] HandshakeAck received, challenge match: {matched}");
                if role == "client" {
                    let peer = String::from_utf8_lossy(&full[32..64]).trim_end().to_string();
                    let detail = if matched { "Connected" } else { "Handshake failed — check the security key" };
                    config::write_status(matched, &peer, detail);
                }
            }
            PACKAGE_TYPE_MOUSE => {
                let x = unpack_u32_le(&full, 16);
                let y = unpack_u32_le(&full, 20);
                let wheel = unpack_u32_le(&full, 24);
                let flags = unpack_u32_le(&full, 28);
                // After a stall, absolute moves queue up: injecting each of
                // them only replays the stall, so skip to the latest. Not one
                // near a screen edge, where relative mode learns which side
                // Windows is on. A skipped move still counts as input.
                if flags == mwb_protocol::input_handling::WM_MOUSEMOVE
                    && mwb_protocol::net::is_absolute_move(&full)
                    && !MouseState::near_edge(x, y)
                    && channel.next_is_absolute_move(&stream, magic_number)
                {
                    mouse_state.note_skipped();
                    continue;
                }
                if let Some(w) = wl.as_deref_mut() {
                    // Relative mode: the cursor was pushed off the edge facing
                    // Windows or a configured neighbour, so ask Windows to switch.
                    if let Some(back) = handle_mouse(w, &mut mouse_state, x, y, wheel, flags, cfg.scroll_speed) {
                        let windows_id = unpack_u32_le(&full, 8);
                        let mut pkg = build_next_machine(next_clip_id, cfg.machine_id, windows_id, back.x, back.y, back.to.unwrap_or(windows_id));
                        next_clip_id = next_clip_id.wrapping_add(1);
                        channel.send_package(&mut stream, magic_number, &mut pkg)?;
                    }
                }
            }
            PACKAGE_TYPE_KEYBOARD => {
                // Verified empirically against real traffic: wVk lives at
                // offset 24 and dwFlags at 28 (mirroring Mouse's WheelDelta/
                // dwFlags slots), not 16/20 as originally assumed.
                let vk = unpack_u32_le(&full, 24);
                let flags = unpack_u32_le(&full, 28);
                if lock_combo.observe(vk, (flags & LLKHF_UP) == 0) {
                    lock_local_machine();
                }
                if let Some(w) = wl.as_deref_mut() {
                    handle_keyboard(w, &mut kb_state, vk, flags);
                }
            }
            PACKAGE_TYPE_HIDE_MOUSE => {
                // Control left this machine: let go of the keys Windows left
                // held, as real MWB does (`ReleaseAllKeys`). Mouse buttons
                // stay held, as there: a release would drop a drag at the edge.
                if unpack_u32_le(&full, 12) == cfg.machine_id
                    && let Some(w) = wl.as_deref_mut()
                {
                    release_keys(w, &mut kb_state);
                }
            }
            PACKAGE_TYPE_CLIPBOARD_TEXT | PACKAGE_TYPE_CLIPBOARD_IMAGE => {
                // Bytes 16-63 of a ClipboardText/ClipboardImage package are
                // one contiguous 48-byte raw-data chunk (not Machine1-4 +
                // MachineName, despite the same package size) — see
                // PROTOCOL.md's clipboard section.
                clipboard_buf.extend_from_slice(&full[16..64]);
                clipboard_kind = Some(package_type);
            }
            PACKAGE_TYPE_CLIPBOARD_DATA_END => {
                let (bytes, kind) = (std::mem::take(&mut clipboard_buf), clipboard_kind);
                let shared_for_put = shared.clone();
                shared.put_if_latest(shared.new_content(), move || match kind {
                    Some(PACKAGE_TYPE_CLIPBOARD_TEXT) => apply_incoming_clipboard_text(&bytes, &shared_for_put),
                    Some(PACKAGE_TYPE_CLIPBOARD_IMAGE) => apply_incoming_clipboard_image(&bytes, &shared_for_put),
                    _ => {}
                });
                clipboard_buf.clear();
                clipboard_kind = None;
            }
            PACKAGE_TYPE_CLIPBOARD => {
                // The "beat" announcing a file is available (real MWB's
                // small "big data available" broadcast). Real MWB only
                // auto-pulls this around its own machine-switch event; this
                // bridge's fixed two-machine topology has no equivalent, so
                // treat any beat as "pull immediately" instead — see
                // PROTOCOL.md. Spawned in its own thread since a full file
                // transfer over a fresh connection could take a while and
                // shouldn't block this connection's own receive loop.
                println!("[{role}] Received a file-available beat, pulling now.");
                let cfg = cfg.clone();
                let shared_for_pull = shared.clone();
                // Reuse this already-live connection's peer address (IP,
                // and scope ID if IPv6 link-local — see with_port) rather
                // than re-resolving cfg.windows_ip's hostname independently
                // — a fresh resolution can non-deterministically pick a
                // different address (confirmed live: it picked an IPv6
                // link-local address once, which Windows' clipboard-server
                // rejected outright as "Unknown" since it only has this
                // machine's IPv4 address on file).
                let peer_addr = stream.peer_addr().ok();
                let number = shared.new_content();
                std::thread::spawn(move || {
                    if let Err(e) = pull_file_from_windows(&cfg, peer_addr, &shared_for_pull, number) {
                        eprintln!("(clipboard: file pull failed: {e})");
                    }
                });
            }
            PACKAGE_TYPE_HI => {
                hi_count += 1;
                if hi_count % 500 == 1 {
                    println!("[{role}] (Hi liveness pings received so far: {hi_count})");
                }
            }
            PACKAGE_TYPE_AWAKE => {
                // Someone is using Windows: keep this machine's screen on
                // (see `keep_idle_off`), on the client connection only.
                if wl.is_some() {
                    keep_idle_off(&mut idle_inhibitor);
                }
            }
            PACKAGE_TYPE_HELLO | PACKAGE_TYPE_BYEBYE | PACKAGE_TYPE_HEARTBEAT | PACKAGE_TYPE_MACHINE_SWITCHED => {}
            _ => {}
        }
    }
}

/// Connects to Windows' *separate* clipboard-server socket (port 15100) to
/// pull a file it just announced via a beat on the message server, and
/// applies it to the local clipboard once fully received. See PROTOCOL.md's
/// clipboard-sync section for the wire format this implements.
fn pull_file_from_windows(cfg: &Config, peer_addr: Option<std::net::SocketAddr>, shared: &ClipboardShared, number: u64) -> std::io::Result<()> {
    let mut stream = match peer_addr {
        Some(addr) => {
            let addr = with_port(addr, FILE_LISTEN_PORT);
            println!("[file-pull] Connecting to {addr} (same address as the live message-server connection)...");
            TcpStream::connect(addr)?
        }
        None => {
            // Fallback if we somehow couldn't read the live connection's
            // peer address — re-resolves the configured host, which risks
            // the IPv4-vs-IPv6 mismatch documented above.
            let addr = format!("{}:{FILE_LISTEN_PORT}", windows_clipboard_host(&cfg.windows_ip));
            println!("[file-pull] Connecting to {addr} (fallback: re-resolved host)...");
            TcpStream::connect(&addr)?
        }
    };
    set_socket_timeouts(&stream);

    let mut channel = Channel::open(&mut stream, &cfg.security_key, Role::Client, Purpose::Clipboard)?;
    println!("[file-pull] Primed.");

    // We're pulling/receiving on this connection, so our handshake type is
    // Clipboard (not ClipboardPush — that's Windows' side, since it's the
    // one about to push the actual bytes). Unlike the message-server's
    // Handshake/HandshakeAck, this handshake has no checksum/magic-number
    // scheme at all — `Type` marshals as a full 4-byte little-endian int on
    // the C# side (confirmed: `Id` sits at FieldOffset(sizeof(PackageType))
    // == 4), so calling `finalize_send_buf` here would write checksum bytes
    // into what Windows reads as the upper 24 bits of the *same* Type
    // field, corrupting it into a value matching neither Clipboard nor
    // ClipboardPush — confirmed live: this is exactly what was producing
    // Windows' "Clipboard connection rejected: Unknown" toast. Send the
    // raw handshake bytes unmodified.
    let hs = build_clipboard_handshake(PACKAGE_TYPE_CLIPBOARD, cfg.machine_id, &cfg.machine_name);
    let peer_hs = channel.clipboard_handshake(&mut stream, &hs, false)?;
    println!("[file-pull] Peer handshake: type={} src={} name={:?}", peer_hs[0], unpack_u32_le(&peer_hs, 8), String::from_utf8_lossy(&peer_hs[32..64]).trim_end());

    let mut header = [0u8; CLIPBOARD_FILE_HEADER_SIZE];
    channel.receive(&mut stream, &mut header)?;
    println!("[file-pull] Read 1024-byte header.");
    let Some((size, name)) = parse_file_header(&header) else {
        eprintln!("[file-pull] Couldn't parse the file header, aborting.");
        return Ok(());
    };
    // size==0 (real MWB stuffs an English error message into `name` on
    // failure, e.g. an unsupported folder) and the 100MB cap are both
    // "not a real file" cases, not something to write to disk.
    if size == 0 || size > MAX_CLIPBOARD_FILE_SIZE {
        eprintln!("[file-pull] Rejected: size={size} name={name:?} (likely a sender-side error, not a real file).");
        return Ok(());
    }

    if name == BIG_PATH_IMAGE_NAME || name == BIG_PATH_TEXT_NAME {
        let mut body = Vec::with_capacity(size);
        channel.receive_body(&mut stream, size, &mut body)?;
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
    let safe_name = windows_basename(&name);
    let copies = clipboard_files_dir().join("copies");
    prune_old_copies(&copies);
    let stamp = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_millis();
    let dir = copies.join(format!("{stamp}-{number}"));
    std::fs::create_dir_all(&dir)?;
    let dest = dir.join(safe_name);
    let written = std::fs::File::create(&dest).and_then(|mut file| channel.receive_body(&mut stream, size, &mut file));
    if let Err(e) = written {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(e);
    }
    println!("[file-pull] Received {safe_name:?} ({size} bytes) from Windows -> {}", dest.display());
    let shared_for_put = shared.clone();
    shared.put_if_latest(number, move || apply_incoming_clipboard_file(&dest, &shared_for_put));
    Ok(())
}

/// Deletes received copies older than a day.
fn prune_old_copies(copies: &Path) {
    let Ok(entries) = std::fs::read_dir(copies) else { return };
    for entry in entries.flatten() {
        let age = entry.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
        if age.is_some_and(|age| age > Duration::from_secs(24 * 3600)) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Serves whichever file is currently pending (see `ClipboardShared`) to a
/// peer that just connected to our clipboard-server listener (port 15100)
/// to pull it — the mirror image of `pull_file_from_windows`. Whether real
/// MWB actually initiates this connection at all is genuinely uncertain
/// (see PROTOCOL.md): its own auto-pull is gated on a "machine switched"
/// event this bridge's topology doesn't have an equivalent of.
fn serve_file_to_peer(mut stream: TcpStream, cfg: &Config, pending: &Arc<Mutex<Option<PendingOutbound>>>) -> std::io::Result<()> {
    let mut channel = Channel::open(&mut stream, &cfg.security_key, Role::Server, Purpose::Clipboard)?;

    // We're about to push the actual bytes, so our handshake type is
    // ClipboardPush, except that v0.103+ only takes a Clipboard as the answer
    // to a pull. No finalize_send_buf here — see the comment in
    // pull_file_from_windows on why this handshake has no checksum scheme.
    let answer = if channel.peer_is_proven() { PACKAGE_TYPE_CLIPBOARD } else { PACKAGE_TYPE_CLIPBOARD_PUSH };
    let hs = build_clipboard_handshake(answer, cfg.machine_id, &cfg.machine_name);
    channel.clipboard_handshake(&mut stream, &hs, true)?;

    let current = pending.lock().unwrap().clone();
    let Some(outbound) = current else {
        println!("[file-serve] Peer connected but nothing is currently pending — sending an empty/error header.");
        let header = build_file_header(0, "Nothing currently available");
        channel.send(&mut stream, &header)?;
        return Ok(());
    };

    let (path, name) = match &outbound {
        PendingOutbound::File(path) => {
            // Behind a `/`, so a name starting with "image" or "text"
            // isn't taken for clipboard data (see `file_header_name`).
            let name = file_header_name(&path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".to_string()));
            (path.clone(), name)
        }
        PendingOutbound::Image(path) => (path.clone(), BIG_PATH_IMAGE_NAME.to_string()),
    };
    // Streamed from disk, so a big file never sits in memory whole.
    let mut file = std::fs::File::open(&path)?;
    let size = file.metadata()?.len() as usize;
    let header = build_file_header(size, &name);
    channel.send(&mut stream, &header)?;
    channel.send_body(&mut stream, &mut std::io::BufReader::new(&mut file), size)?;
    println!("[file-serve] Sent {name:?} ({size} bytes) to peer.");
    Ok(())
}

/// Listens on the clipboard-server port (15100) for Windows connecting in
/// to pull whatever's pending (a file or a big clipboard image). Mirrors
/// `run_server_listener`'s shape.
fn run_file_server_listener(cfg: Config, pending: Arc<Mutex<Option<PendingOutbound>>>) {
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
                set_socket_timeouts(&stream);
                let cfg = cfg.clone();
                let pending = pending.clone();
                std::thread::spawn(move || {
                    if let Err(e) = serve_file_to_peer(stream, &cfg, &pending) {
                        eprintln!("[file-serve] Session ended: {e}");
                    }
                });
            }
            Err(e) => eprintln!("[file-serve] Accept error: {e}"),
        }
    }
}

/// Outbound leg: connects to Windows' message server and injects decoded
/// Mouse/Keyboard into Wayland. This is the connection real input forwarding
/// (and outbound clipboard sync) runs over.
///
/// Publishes a clone of the live stream into `current_stream` for the
/// resume-watcher thread to shut down on demand (see `run_resume_watcher`) —
/// cleared again once this session ends for any reason, so the watcher never
/// shuts down a stale, already-dead connection.
fn run_client(
    cfg: &Config,
    wl: &mut WaylandInput,
    clipboard_rx: &Receiver<LocalCopy>,
    shared: &ClipboardShared,
    current_stream: &Arc<Mutex<Option<TcpStream>>>,
    connected: &mut Option<std::time::Instant>,
) -> std::io::Result<()> {
    println!("Connecting to {}...", cfg.windows_ip);
    config::write_status(false, "", "Connecting...");
    let stream = TcpStream::connect(&cfg.windows_ip)?;
    *connected = Some(std::time::Instant::now());
    set_socket_timeouts(&stream);
    // Input replies go one package at a time; don't let Nagle hold one back
    // behind a pending ACK.
    let _ = stream.set_nodelay(true);
    if let Ok(clone) = stream.try_clone() {
        *current_stream.lock().unwrap() = Some(clone);
    }
    let result = run_session(stream, Some(&mut *wl), "client", cfg, Some(clipboard_rx), shared);
    *current_stream.lock().unwrap() = None;
    // Anything still held when the connection dropped would stay down.
    wl.release_everything();
    result
}

/// Watches logind's `PrepareForSleep` signal on the system bus — an
/// unprivileged read-only subscription, the same mechanism Omarchy's own
/// pre-suspend lock monitor (`omarchy-system-sleep-monitor`) already uses, so
/// no root/setup beyond `dbus-monitor` being installed (it already is, as an
/// Omarchy dependency).
///
/// Why this exists: a laptop suspend leaves the live TCP connection to
/// Windows silently dead for the entire sleep duration (no FIN/RST — the
/// kernel just stops), and `SOCKET_TIMEOUT`'s clock only really starts
/// ticking down after resume, since read timeouts don't fire while the
/// machine itself is suspended. Confirmed live: a 46-minute suspend meant
/// ~5.5 more minutes of "control doesn't work" after waking before the
/// existing timeout noticed and reconnected on its own. `PrepareForSleep`
/// fires twice — `true` right before suspending, `false` right after
/// resuming — only the resume edge matters here: forcing a reconnect before
/// suspend would just reconnect into a connection that's about to die
/// anyway. On resume, force-closing the tracked stream makes the blocked
/// read in `run_session` return an EOF error immediately, which the main
/// loop's existing "log it, sleep 3s, reconnect" handling already deals
/// with — no new error handling needed, just making the existing reconnect
/// happen right away instead of up to `SOCKET_TIMEOUT` later. If the network
/// itself isn't back up yet, `run_client`'s own `TcpStream::connect` simply
/// fails and the normal 3s retry loop keeps trying, same as any other
/// reconnect.
///
/// Best-effort: if `dbus-monitor` can't be spawned (missing binary, no
/// system bus), this just logs once and returns — suspend/resume falls back
/// to the plain `SOCKET_TIMEOUT` behavior, exactly as before this existed.
fn run_resume_watcher(current_stream: Arc<Mutex<Option<TcpStream>>>) {
    let mut child = match Command::new("dbus-monitor")
        .args([
            "--system",
            "type='signal',sender='org.freedesktop.login1',interface='org.freedesktop.login1.Manager',member='PrepareForSleep'",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "[resume-watch] Couldn't start dbus-monitor ({e}) — suspend/resume will fall back to the {}s socket timeout.",
                SOCKET_TIMEOUT.as_secs()
            );
            return;
        }
    };
    let Some(stdout) = child.stdout.take() else { return };
    println!("[resume-watch] Watching logind for suspend/resume.");
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        if line.contains("boolean false") {
            if let Some(stream) = current_stream.lock().unwrap().as_ref() {
                println!("[resume-watch] Resumed from suspend — forcing an immediate reconnect instead of waiting out the socket timeout.");
                let _ = stream.shutdown(Shutdown::Both);
            }
        }
    }
}

/// Inbound leg: accepts Windows' own outbound connection back to us (the
/// reverse half of the pair it expects between two machines). Runs forever
/// in its own thread; each accepted connection gets its own thread since
/// nothing here touches the single-threaded Wayland event queue.
fn run_server_listener(cfg: Config, shared: ClipboardShared) {
    let listener = match TcpListener::bind(("0.0.0.0", LISTEN_PORT)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[server] Failed to bind :{LISTEN_PORT} for the reverse connection: {e}");
            return;
        }
    };
    println!("[server] Listening on :{LISTEN_PORT} for Windows' reverse connection.");

    for conn in listener.incoming() {
        match conn {
            Ok(stream) => {
                println!("[server] Accepted connection from {:?}", stream.peer_addr());
                set_socket_timeouts(&stream);
                let cfg = cfg.clone();
                let shared = shared.clone();
                std::thread::spawn(move || {
                    if let Err(e) = run_session(stream, None, "server", &cfg, None, &shared) {
                        eprintln!("[server] Session ended: {e}");
                    }
                });
            }
            Err(e) => eprintln!("[server] Accept error: {e}"),
        }
    }
}

fn main() {
    let cfg = loop {
        if let Some(cfg) = config::load_config() {
            break cfg;
        }
        config::write_status(
            false,
            "",
            "Not configured — set Security Key, Windows IP, and Machine Name from the Omarchy bar widget, then restart.",
        );
        eprintln!("No valid config at ~/.local/share/omarchy-mwb-bridge/config.json yet — waiting...");
        std::thread::sleep(Duration::from_secs(5));
    };

    println!(
        "mwb-omarchy-bridge daemon starting. Creating Wayland virtual input devices (XKB layout {:?} variant {:?})...",
        cfg.xkb_layout, cfg.xkb_variant
    );
    let mut wl = WaylandInput::new(&cfg.xkb_layout, &cfg.xkb_variant);
    println!("Wayland input ready. Entering connect/reconnect loop.");

    let clipboard_shared = ClipboardShared::new();
    let (clip_tx, clip_rx) = mpsc::channel::<LocalCopy>();

    {
        let cfg = cfg.clone();
        let shared = clipboard_shared.clone();
        std::thread::spawn(move || run_server_listener(cfg, shared));
    }
    {
        let cfg = cfg.clone();
        let pending = clipboard_shared.pending_outbound.clone();
        std::thread::spawn(move || run_file_server_listener(cfg, pending));
    }
    {
        let shared = clipboard_shared.clone();
        std::thread::spawn(move || run_clipboard_watcher(clip_tx, shared));
    }

    let current_stream: Arc<Mutex<Option<TcpStream>>> = Arc::new(Mutex::new(None));
    {
        let current_stream = current_stream.clone();
        std::thread::spawn(move || run_resume_watcher(current_stream));
    }

    let mut delay = RECONNECT_FIRST;
    loop {
        let mut connected = None;
        let result = run_client(&cfg, &mut wl, &clip_rx, &clipboard_shared, &current_stream, &mut connected);
        // A connection that worked for a while (cut by suspend or Windows
        // restarting its side) is retried at once; failing attempts back off.
        // Timed from when it connected: a connect that hangs for minutes
        // on an unreachable PC isn't a connection that worked.
        let worked = connected.is_some_and(|at: std::time::Instant| at.elapsed() >= RECONNECT_WORKED);
        delay = if worked { RECONNECT_FIRST } else { (delay * 2).min(RECONNECT_MAX) };
        if let Err(e) = result {
            eprintln!("Connection ended: {e}. Reconnecting in {} ms...", delay.as_millis());
            config::write_status(false, "", &format!("Disconnected: {e}. Reconnecting..."));
        }
        std::thread::sleep(delay);
    }
}

// How long to wait before reconnecting: RECONNECT_FIRST after a connection
// that lasted RECONNECT_WORKED, then doubling up to RECONNECT_MAX while
// attempts keep failing.
const RECONNECT_FIRST: Duration = Duration::from_millis(250);
const RECONNECT_MAX: Duration = Duration::from_secs(4);
const RECONNECT_WORKED: Duration = Duration::from_secs(5);
