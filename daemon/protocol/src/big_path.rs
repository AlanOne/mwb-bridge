// Files and big clipboard images, which don't fit between the packages on
// the message connection: they go over a connection of their own to the
// other side's clipboard-server port (15100), one item each. This is both
// bridges' half of that. See PROTOCOL.md's big-path and ClipboardAsk
// sections.

use std::io::Read;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::channel::{Channel, Purpose, Role};
use crate::config::Config;
use crate::mwb_protocol::*;

/// MWB's "clipboard server" port (BASE_PORT), on every machine.
pub const FILE_LISTEN_PORT: u16 = 15100;

/// Something to send, and the name its header carries.
pub type Item = (PathBuf, String);

/// A file, by its base name (the only part Windows keeps), behind a `/`
/// (see `file_header_name`).
pub fn file_item(path: &Path) -> Item {
    (path.to_path_buf(), file_header_name(&path.file_name().map_or_else(|| "file".to_string(), |n| n.to_string_lossy().into_owned())))
}

/// A PNG file that's a clipboard image, not a file someone copied.
pub fn image_item(path: &Path) -> Item {
    (path.to_path_buf(), BIG_PATH_IMAGE_NAME.to_string())
}

/// Whether what's being sent is still wanted (nothing newer was copied).
pub type StillCurrent<'a> = &'a dyn Fn() -> bool;

/// Why `path` can't be sent to Windows, if it can't. Real MWB refuses
/// folders ("zip it first") and anything over 100MB.
pub fn unsendable_reason(path: &Path) -> Option<&'static str> {
    match std::fs::metadata(path) {
        Err(_) => Some("it can't be read"),
        Ok(m) if m.is_dir() => Some("folders aren't supported, zip it first"),
        Ok(m) if !m.is_file() => Some("it isn't a regular file"),
        // Windows takes a size of 0 for an error.
        Ok(m) if m.len() == 0 => Some("it's empty"),
        Ok(m) if m.len() as usize > MAX_CLIPBOARD_FILE_SIZE => Some("it's over 100MB"),
        Ok(_) => None,
    }
}

/// Splits dragged files into those that can go to Windows, in their
/// original order, and those that can't, with why.
pub fn split_sendable(paths: Vec<PathBuf>) -> (Vec<PathBuf>, Vec<(PathBuf, &'static str)>) {
    let mut send = Vec::new();
    let mut skip = Vec::new();
    for path in paths {
        match unsendable_reason(&path) {
            None => send.push(path),
            Some(reason) => skip.push((path, reason)),
        }
    }
    (send, skip)
}

/// Announces big-path content (a big image, or a copied file) to the peer:
/// the `Clipboard` beat, then — if we've learned the peer's machine ID from
/// something it's sent us already — a `MachineSwitched` addressed directly
/// to it. Windows only fetches announced content around a switch
/// (Receiver.cs's MachineSwitched case, or its own switch back to itself
/// within 30s of the beat); the `MachineSwitched` makes it fetch right away,
/// which reaches us as a ClipboardAsk (see `push_to_windows`). Real switches
/// also send `HideMouse` first; it's left out here, since on Windows it
/// hides the cursor and releases every held key while the user is still
/// working on the Mac.
pub fn announce_big(
    stream: &mut TcpStream,
    channel: &mut Channel,
    magic_number: u32,
    src_id: u32,
    peer_machine_id: Option<u32>,
) -> std::io::Result<()> {
    use rand::RngExt;
    let mut beat = build_clipboard_beat(rand::rng().random(), src_id);
    channel.send_package(stream, magic_number, &mut beat)?;

    if let Some(des_id) = peer_machine_id {
        let mut switched = build_machine_switched(rand::rng().random(), src_id, des_id);
        channel.send_package(stream, magic_number, &mut switched)?;
    } else {
        eprintln!("(clipboard: haven't learned the peer's machine ID yet, skipping MachineSwitched — beat sent alone, may not trigger a real pull)");
    }
    Ok(())
}

/// `addr` with another port. An IPv6 link-local address keeps its scope ID,
/// which it can't be reached without (a new `SocketAddr` would lose it).
pub fn with_port(mut addr: SocketAddr, port: u16) -> SocketAddr {
    addr.set_port(port);
    addr
}

/// Windows' clipboard-server port, at the address the live message
/// connection uses: resolving the name again can give one that Windows
/// refuses this machine on (see PROTOCOL.md).
pub fn windows_clipboard_addr(cfg: &Config, peer_addr: Option<SocketAddr>) -> std::io::Result<SocketAddr> {
    use std::net::ToSocketAddrs;
    match peer_addr {
        Some(addr) => Ok(with_port(addr, FILE_LISTEN_PORT)),
        None => {
            let host = cfg.windows_ip.rsplit_once(':').map(|(h, _)| h).unwrap_or(&cfg.windows_ip);
            (host, FILE_LISTEN_PORT).to_socket_addrs()?.next().ok_or_else(|| std::io::Error::other("Windows' address didn't resolve"))
        }
    }
}

fn connect_clipboard(addr: SocketAddr) -> std::io::Result<TcpStream> {
    let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(10))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(300)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(300)));
    Ok(stream)
}

/// A pull from Windows' clipboard-server socket with the header read, ready
/// for its body.
pub struct Pull {
    stream: TcpStream,
    channel: Channel,
    pub size: usize,
    pub name: String,
}

impl Pull {
    pub fn read_body_into(&mut self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        self.channel.receive_body(&mut self.stream, self.size, out)
    }
}

/// Connects to Windows' separate clipboard-server socket (port 15100) and
/// reads the header of whatever it has for us: a big-path image (name
/// `"image"`), big-path text (name `"text"`) or a copied or dragged file
/// (name = its full Windows path).
/// `post_action` tells Windows why we're asking (`POST_ACTION_*`). What
/// Windows can't send comes as a size-0 header that says why, which is the
/// error then (see `refusal`).
pub fn open_pull(cfg: &Config, peer_addr: Option<SocketAddr>, post_action: u32) -> std::io::Result<Pull> {
    let mut stream = connect_clipboard(windows_clipboard_addr(cfg, peer_addr)?)?;
    let mut channel = Channel::open(&mut stream, &cfg.security_key, Role::Client, Purpose::Clipboard)?;

    // Pulling/receiving, so our handshake type is Clipboard (not
    // ClipboardPush — that's Windows' side, since it's about to push the
    // actual bytes). No finalize_send_buf here — this handshake has no
    // checksum/magic-number scheme, unlike the message server's.
    let hs = build_clipboard_handshake_with_action(PACKAGE_TYPE_CLIPBOARD, post_action, cfg.machine_id, &cfg.machine_name);
    channel.clipboard_handshake(&mut stream, &hs, false)?;

    let mut header = [0u8; CLIPBOARD_FILE_HEADER_SIZE];
    channel.receive(&mut stream, &mut header)?;
    let Some((size, name)) = parse_file_header(&header) else {
        return Err(std::io::Error::other("Windows sent something unreadable"));
    };
    if size == 0 {
        return Err(std::io::Error::other(refusal(&name)));
    }
    if size > MAX_CLIPBOARD_FILE_SIZE {
        return Err(std::io::Error::other(format!("{} is over 100 MB", safe_file_name(&name))));
    }
    Ok(Pull { stream, channel, size, name })
}

/// Why Windows sent nothing, from the name in its size-0 header:
/// `C:\path\name - Folder is not supported, zip it first!`, or
/// `C:\path\name not found!`, or just the path for an empty file.
fn refusal(name: &str) -> String {
    match name.rsplit_once(" - ") {
        Some((path, why)) if why.ends_with('!') => format!("{}: {}", safe_file_name(path), why.trim_end_matches('!')),
        _ if name.ends_with('!') => safe_file_name(name.trim_end_matches('!')),
        _ => format!("{} is empty", safe_file_name(name)),
    }
}

/// The header's `name` is a full Windows path (`C:\Users\...\file.txt`) —
/// `Path::file_name` only splits on `/` here, so split on both manually
/// (the Linux build hit this live: a file landed named with the literal
/// full path). Also refuses `.`/`..`/empty, which would otherwise make
/// `dir.join` resolve outside the received-files directory.
pub fn safe_file_name(windows_path: &str) -> String {
    let base = windows_path.rsplit(['/', '\\']).next().unwrap_or(windows_path).trim();
    match base {
        "" | "." | ".." => "received-file".to_string(),
        _ => fit_name(base, ""),
    }
}

/// `name` with `before_extension` added there, and cut before that to a length
/// the disk accepts. Windows' names can be too long here: Linux counts 255 bytes, Windows (and macOS) characters.
pub fn fit_name(name: &str, before_extension: &str) -> String {
    const LONGEST: usize = 255;
    let size = |c: char| if cfg!(target_os = "macos") { c.len_utf16() } else { c.len_utf8() };
    let whole = Path::new(name);
    let stem = whole.file_stem().unwrap_or_default().to_string_lossy();
    let extension = whole.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    // Not an extension if it's as long as that.
    let (stem, extension) = if extension.len() > 100 { (name.into(), String::new()) } else { (stem, extension) };
    let end = format!("{before_extension}{extension}");
    let mut left = LONGEST - end.chars().map(size).sum::<usize>().min(LONGEST);
    let kept: String = stem
        .chars()
        .take_while(|c| {
            let fits = size(*c) <= left;
            left = left.saturating_sub(size(*c));
            fits
        })
        .collect();
    format!("{kept}{end}")
}

/// Sends one item as the 1024-byte header plus body, over a clipboard-
/// server connection whose handshake is done. It stops (an error, the
/// connection then dropped) once the item isn't wanted any more.
fn send_item(out: &mut impl std::io::Write, channel: &mut Channel, (path, name): &Item, current: StillCurrent) -> std::io::Result<()> {
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len() as usize;
    // Not even the header for content that's already stale.
    if !current() {
        return Err(superseded_error());
    }
    let header = build_file_header(size, name);
    channel.send(out, &header)?;
    channel.send_body(out, &mut std::io::BufReader::new(&mut file), size)?;
    println!("[big-send] Sent {name:?} ({size} bytes) to Windows.");
    Ok(())
}

/// Answers Windows connecting to our port to pull something, with what
/// `item` gives once the connection is set up. A pull carries one item.
/// Windows usually asks for a push instead (`push_all`); it only pulls over
/// a message connection it opened itself.
pub fn serve(mut stream: TcpStream, cfg: &Config, item: impl FnOnce() -> Option<Item>) -> std::io::Result<()> {
    let mut channel = Channel::open(&mut stream, &cfg.security_key, Role::Server, Purpose::Clipboard)?;

    // Answering a pull, v0.103+ only takes a Clipboard, as real MWB answers
    // on every version. v0.102 got ClipboardPush from here all along.
    let answer = if channel.peer_is_proven() { PACKAGE_TYPE_CLIPBOARD } else { PACKAGE_TYPE_CLIPBOARD_PUSH };
    let hs = build_clipboard_handshake(answer, cfg.machine_id, &cfg.machine_name);
    channel.clipboard_handshake(&mut stream, &hs, true)?;

    let Some(item) = item() else {
        let header = build_file_header(0, "Nothing currently available");
        return channel.send(&mut stream, &header);
    };
    send_item(&mut stream, &mut channel, &item, &|| true)
}

fn superseded_error() -> std::io::Error {
    std::io::Error::other("a newer copy replaced it")
}

/// Writes to `inner` in pieces of at most 64KB, failing before any piece
/// once it isn't `current` any more: so a push of stale content stops within
/// one piece, even when the last of it was already read from disk.
struct WhileCurrent<'a, W> {
    inner: W,
    current: StillCurrent<'a>,
}

impl<W: std::io::Write> std::io::Write for WhileCurrent<'_, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if !(self.current)() {
            return Err(superseded_error());
        }
        self.inner.write(&buf[..buf.len().min(64 * 1024)])
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Ends a connection with a reset rather than a close: Windows then gets a
/// read error, which it only logs, instead of an end of data, after which
/// it would apply a complete body (stale content over a newer copy) or
/// show an error toast for a short one.
fn reset(stream: &TcpStream) {
    use std::os::fd::AsRawFd;
    let linger = libc::linger { l_onoff: 1, l_linger: 0 };
    // SAFETY: a live socket and a correctly sized linger struct.
    unsafe {
        libc::setsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_LINGER, &linger as *const _ as *const libc::c_void, std::mem::size_of::<libc::linger>() as libc::socklen_t);
    }
}

/// Pushes each item to Windows' clipboard-server port at `addr`, over a
/// connection of its own, strictly one after another: Windows handles one
/// transfer at a time and refuses a new one that waits more than 3s for the
/// last (Clipboard.cs's ExecuteClipboardReceive). `post_action` is echoed
/// from the ClipboardAsk this answers and tells Windows what to do with it.
/// A failed item is logged and skipped. Returns those, with why.
pub fn push_all<'a>(cfg: &Config, addr: SocketAddr, post_action: u32, items: &'a [Item], current: StillCurrent) -> Vec<(&'a Item, std::io::Error)> {
    let mut failed = Vec::new();
    for (i, item) in items.iter().enumerate() {
        if let Err(e) = push_item(cfg, addr, post_action, item, current) {
            eprintln!("[big-send] Sending {:?} ({} of {}) failed: {e}", item.1, i + 1, items.len());
            failed.push((item, e));
        }
    }
    failed
}

fn push_item(cfg: &Config, addr: SocketAddr, post_action: u32, item: &Item, current: StillCurrent) -> std::io::Result<()> {
    // Gone or unreadable: better not to bother Windows with a connection
    // that breaks off.
    std::fs::File::open(&item.0)?;
    let mut stream = connect_clipboard(addr)?;
    let mut channel = Channel::open(&mut stream, &cfg.security_key, Role::Client, Purpose::Clipboard)?;

    let hs = build_clipboard_handshake_with_action(PACKAGE_TYPE_CLIPBOARD_PUSH, post_action, cfg.machine_id, &cfg.machine_name);
    channel.clipboard_handshake(&mut stream, &hs, true)?;

    let sent = send_item(&mut WhileCurrent { inner: &mut stream, current }, &mut channel, item, current);
    // Superseded while (or just after) sending: reset rather than close, so
    // Windows doesn't apply it, or toast about a short one.
    if !current() {
        reset(&stream);
        return Err(superseded_error());
    }
    sent?;
    // Windows keeps reading past the file's size until we close our side,
    // then saves the file and closes its side: wait for that, so the next
    // transfer doesn't arrive while this one is still being saved.
    stream.shutdown(std::net::Shutdown::Write)?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
    let mut rest = Vec::new();
    let _ = stream.read_to_end(&mut rest);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;

    /// Plays Windows' side of pushed transfers (Clipboard.cs's receive
    /// path) for `count` connections, on v0.103+ (`records`) or v0.102:
    /// handshake, header, body, then keeps reading until the sender closes its side, as Windows does, and only
    /// then closes. Returns each file's name and bytes.
    fn fake_windows(listener: TcpListener, key: String, count: usize, records: bool) -> std::thread::JoinHandle<Vec<(String, Vec<u8>, u32)>> {
        std::thread::spawn(move || {
            let mut received = Vec::new();
            for _ in 0..count {
                let (mut s, _) = listener.accept().unwrap();
                let mut channel = Channel::open_as_windows(&mut s, &key, Role::Server, Purpose::Clipboard, records).unwrap();
                let hs = build_clipboard_handshake(PACKAGE_TYPE_CLIPBOARD, 7, "windows");
                let peer_hs = channel.clipboard_handshake(&mut s, &hs, false).unwrap();
                assert_eq!(peer_hs[0], PACKAGE_TYPE_CLIPBOARD_PUSH);
                let post_action = unpack_u32_le(&peer_hs, 16);
                let mut header = [0u8; CLIPBOARD_FILE_HEADER_SIZE];
                channel.receive(&mut s, &mut header).unwrap();
                let (size, name) = parse_file_header(&header).unwrap();
                let mut body = Vec::new();
                channel.receive_body(&mut s, size, &mut body).unwrap();
                // Windows reads on past the size until the sender closes.
                let mut rest = Vec::new();
                s.read_to_end(&mut rest).unwrap();
                received.push((name, body, post_action));
            }
            received
        })
    }

    #[test]
    fn several_files_are_pushed_one_connection_each_in_order() {
        let dir = std::env::temp_dir().join(format!("mwb-push-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // A name starting with "image" would be taken for clipboard data
        // if it went bare (B12).
        let (a, b) = (dir.join("image001.txt"), dir.join("two.bin"));
        std::fs::write(&a, b"first file").unwrap();
        std::fs::write(&b, vec![7u8; 64]).unwrap(); // a multiple of 32: needs the full padding tail

        for records in [true, false] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let key = "SharedKey0123456".to_string();
            let windows = fake_windows(listener, key.clone(), 2, records);

            let cfg: Config = serde_json::from_value(serde_json::json!({
                "security_key": key, "windows_ip": "unused", "machine_name": "mac", "machine_id": 3,
            }))
            .unwrap();
            let items = [file_item(&a), file_item(&dir.join("gone")), file_item(&b)];
            let failed = push_all(&cfg, addr, POST_ACTION_DESKTOP, &items, &|| true);
            assert_eq!(failed.iter().map(|(item, _)| &item.1).collect::<Vec<_>>(), ["/gone"]);

            let received = windows.join().unwrap();
            assert_eq!(received, vec![
                ("/image001.txt".to_string(), b"first file".to_vec(), POST_ACTION_DESKTOP),
                ("/two.bin".to_string(), vec![7u8; 64], POST_ACTION_DESKTOP),
            ]);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_pull_gets_what_is_waiting_or_an_empty_header() {
        let file = std::env::temp_dir().join(format!("mwb-serve-test-{}.txt", std::process::id()));
        std::fs::write(&file, b"waiting").unwrap();
        let cfg: Config = serde_json::from_value(serde_json::json!({
            "security_key": "SharedKey0123456", "windows_ip": "unused", "machine_name": "mac", "machine_id": 3,
        }))
        .unwrap();
        for (records, waiting) in [(true, true), (false, true), (true, false)] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let key = cfg.security_key.clone();
            let windows = std::thread::spawn(move || {
                let mut s = TcpStream::connect(addr).unwrap();
                let mut channel = Channel::open_as_windows(&mut s, &key, Role::Client, Purpose::Clipboard, records).unwrap();
                channel.clipboard_handshake(&mut s, &build_clipboard_handshake(PACKAGE_TYPE_CLIPBOARD, 7, "windows"), false).unwrap();
                let mut header = [0u8; CLIPBOARD_FILE_HEADER_SIZE];
                channel.receive(&mut s, &mut header).unwrap();
                let (size, _) = parse_file_header(&header).unwrap();
                let mut body = Vec::new();
                if size > 0 {
                    channel.receive_body(&mut s, size, &mut body).unwrap();
                }
                body
            });
            let (stream, _) = listener.accept().unwrap();
            serve(stream, &cfg, || waiting.then(|| file_item(&file))).unwrap();
            assert_eq!(windows.join().unwrap(), if waiting { b"waiting".to_vec() } else { Vec::new() });
        }
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn names_are_cut_to_what_the_disk_takes() {
        assert_eq!(safe_file_name(r"C:\Users\a\report.txt"), "report.txt");
        assert_eq!(fit_name("report.txt", " (2)"), "report (2).txt");
        assert_eq!(fit_name(".bashrc", " (2)"), ".bashrc (2)");
        let long = fit_name(&format!("{}.txt", "報".repeat(255)), " (2)");
        assert!(long.starts_with("報報") && long.ends_with("報 (2).txt"));
        let dir = std::env::temp_dir().join(format!("mwb-long-names-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in [long, safe_file_name(&"ž".repeat(255)), safe_file_name(&format!("a.{}", "b".repeat(300)))] {
            std::fs::write(dir.join(name), b"").unwrap();
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_push_stops_once_it_isnt_wanted_any_more() {
        let wanted = std::cell::Cell::new(true);
        let mut sink = Vec::new();
        let still = || wanted.get();
        let mut out = WhileCurrent { inner: &mut sink, current: &still };
        out.write_all(&[1u8; 100_000]).unwrap();
        wanted.set(false);
        assert!(out.write(&[1u8]).is_err());
        assert_eq!(sink.len(), 100_000);
    }

    #[test]
    fn windows_reasons_for_sending_nothing_are_readable() {
        assert_eq!(refusal(r"C:\Users\a\My - Stuff - Folder is not supported, zip it first!"), "My - Stuff: Folder is not supported, zip it first");
        assert_eq!(refusal(r"C:\Users\a\gone.txt not found!"), "gone.txt not found");
        assert_eq!(refusal(r"C:\Users\a\none.txt"), "none.txt is empty");
    }

    #[test]
    fn regular_files_are_sendable_and_folders_are_not() {
        let dir = std::env::temp_dir().join(format!("mwb-drag-out-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("note.txt");
        std::fs::write(&file, b"hi").unwrap();

        assert_eq!(unsendable_reason(&file), None);
        std::fs::write(dir.join("empty"), b"").unwrap();
        assert_eq!(unsendable_reason(&dir.join("empty")), Some("it's empty"));
        assert_eq!(unsendable_reason(&dir), Some("folders aren't supported, zip it first"));
        assert_eq!(unsendable_reason(&dir.join("missing")), Some("it can't be read"));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_mixed_drag_keeps_the_sendable_files_in_order() {
        let dir = std::env::temp_dir().join(format!("mwb-drag-out-split-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("folder")).unwrap();
        let (a, b) = (dir.join("a.txt"), dir.join("b.txt"));
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();

        let (send, skip) = split_sendable(vec![a.clone(), dir.join("folder"), b.clone()]);
        assert_eq!(send, vec![a, b]);
        assert_eq!(skip, vec![(dir.join("folder"), "folders aren't supported, zip it first")]);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
