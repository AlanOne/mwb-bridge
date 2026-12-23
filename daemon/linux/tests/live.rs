// Runs the real daemon on a Wayland desktop against a stand-in for the
// Windows PC, on both versions of MWB's encryption. Not covered: connections
// Windows makes to the daemon (the stand-in has those ports). Needs a compositor and
// `wl-clipboard`, and uses the clipboard: run it with live-test/run.sh, in a
// container, not on a desktop someone is using.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mwb_protocol::channel::{Channel, Purpose, Role};
use mwb_protocol::companion::{self as proto, FileInfo, Hello, Offer};
use mwb_protocol::mwb_protocol::*;
use mwb_protocol::rich_text::RichText;

const KEY: &str = "SharedKey0123456";
/// Windows' and the daemon's machine ids.
const PC: u32 = 1;
const US: u32 = 2;
/// The PC's own loopback address: the daemon can't listen on the same ports
/// then, which it doesn't need to here.
const PC_IP: &str = "127.0.0.2";

/// Windows' end of a message connection.
struct Pc {
    stream: TcpStream,
    channel: Channel,
    magic: u32,
    next_id: u32,
}

impl Pc {
    /// Takes the daemon's connection, and does the handshake.
    fn accept(listener: &TcpListener, records: bool) -> Self {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let channel = Channel::open_as_windows(&mut stream, KEY, Role::Server, Purpose::Messages, records).unwrap();
        let mut pc = Self { stream, channel, magic: get_24bit_hash(KEY), next_id: 100 };
        let mut hello = build_handshake(1, PC, [1, 2, 3, 4], "WINPC");
        pc.send(&mut hello);
        let theirs = pc.expect(PACKAGE_TYPE_HANDSHAKE);
        if !records {
            pc.send(&mut build_handshake_ack(&theirs, PC, "WINPC"));
        }
        pc
    }

    fn send(&mut self, package: &mut [u8]) {
        self.channel.send_package(&mut self.stream, self.magic, package).unwrap();
    }

    /// A package of `kind` to the daemon's machine, with `words` from byte
    /// 16 on.
    fn send_words(&mut self, kind: u8, words: [u32; 4]) {
        let mut buf = vec![0u8; if is_big_package(kind) { PACKAGE_SIZE_EX } else { PACKAGE_SIZE }];
        buf[0] = kind;
        self.next_id += 1;
        for (i, word) in [self.next_id, PC, US].into_iter().chain(words).enumerate() {
            buf[4 + i * 4..8 + i * 4].copy_from_slice(&word.to_le_bytes());
        }
        self.send(&mut buf);
    }

    fn receive(&mut self) -> Vec<u8> {
        let mut full = vec![0u8; PACKAGE_SIZE];
        self.channel.receive(&mut self.stream, &mut full).unwrap();
        let kind = full[0];
        assert!(validate_and_clean_recv_buf(&mut full, self.magic));
        if is_big_package(kind) {
            full.resize(PACKAGE_SIZE_EX, 0);
            self.channel.receive(&mut self.stream, &mut full[PACKAGE_SIZE..]).unwrap();
        }
        full
    }

    /// The next package of `kind`, skipping others.
    fn expect(&mut self, kind: u8) -> Vec<u8> {
        loop {
            let package = self.receive();
            if package[0] == kind {
                return package;
            }
            assert_ne!(package[0], PACKAGE_TYPE_NEXT_MACHINE, "switched back unasked");
        }
    }

    fn expect_text(&mut self) -> RichText {
        let mut payload = self.expect(PACKAGE_TYPE_CLIPBOARD_TEXT)[16..].to_vec();
        loop {
            let package = self.receive();
            match package[0] {
                PACKAGE_TYPE_CLIPBOARD_TEXT => payload.extend_from_slice(&package[16..]),
                PACKAGE_TYPE_CLIPBOARD_DATA_END => return RichText::decode(&payload).unwrap(),
                other => panic!("package {other} in the middle of text"),
            }
        }
    }

    /// Asks for what was announced, and takes it on the clipboard port.
    fn fetch(&mut self, listener: &TcpListener, records: bool) -> (String, Vec<u8>) {
        self.send_words(PACKAGE_TYPE_CLIPBOARD_ASK, [POST_ACTION_OTHER, 0, 0, 0]);
        let (mut s, _) = listener.accept().unwrap();
        let mut channel = Channel::open_as_windows(&mut s, KEY, Role::Server, Purpose::Clipboard, records).unwrap();
        let hs = channel.clipboard_handshake(&mut s, &build_clipboard_handshake(PACKAGE_TYPE_CLIPBOARD, PC, "WINPC"), false).unwrap();
        assert_eq!(hs[0], PACKAGE_TYPE_CLIPBOARD_PUSH);
        let mut header = [0u8; CLIPBOARD_FILE_HEADER_SIZE];
        channel.receive(&mut s, &mut header).unwrap();
        let (size, name) = parse_file_header(&header).unwrap();
        let mut body = Vec::new();
        channel.receive_body(&mut s, size, &mut body).unwrap();
        s.read_to_end(&mut Vec::new()).unwrap();
        (name, body)
    }
}

/// A program whose output is collected, killed at the end.
struct Running {
    child: Child,
    output: Arc<Mutex<String>>,
}

impl Running {
    fn start(command: &mut Command, echo: bool) -> Self {
        let mut child = command.stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().unwrap();
        let output = Arc::new(Mutex::new(String::new()));
        let (lines, collected) = (BufReader::new(child.stdout.take().unwrap()).lines(), output.clone());
        std::thread::spawn(move || {
            for line in lines.map_while(Result::ok) {
                if echo {
                    println!("  | {line}");
                }
                *collected.lock().unwrap() += &(line + "\n");
            }
        });
        Self { child, output }
    }

    fn wait_for(&self, text: &str) {
        eventually(&format!("{text:?} in the output"), || self.output.lock().unwrap().contains(text).then_some(()));
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn eventually<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let started = Instant::now();
    loop {
        if let Some(found) = check() {
            return found;
        }
        assert!(started.elapsed() < Duration::from_secs(10), "waited too long for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn copy(kind: &str, bytes: &[u8]) {
    let mut child = Command::new("wl-copy").args(["--type", kind]).stdin(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(bytes).unwrap();
    assert!(child.wait().unwrap().success());
}

fn pasted(kind: &str) -> Vec<u8> {
    Command::new("wl-paste").args(["--no-newline", "--type", kind]).output().unwrap().stdout
}

fn file_uris(paths: &[&Path]) -> Vec<u8> {
    paths.iter().map(|p| format!("file://{}\r\n", p.display())).collect::<String>().into_bytes()
}

fn session(records: bool) {
    println!("== the PC speaks {}", if records { "v0.103+" } else { "v0.102" });
    let home = std::env::temp_dir().join(format!("mwb-live-{}-{records}", std::process::id()));
    let config_dir = home.join(".local/share/omarchy-mwb-bridge");
    std::fs::create_dir_all(&config_dir).unwrap();
    // The first PC isn't there, so it has to move on to the second.
    let config = serde_json::json!({
        "security_key": "SomeOtherKey0000", "windows_ip": "127.0.0.3:15101", "machine_name": "omarchy", "machine_id": US,
        "other_windows_pcs": [{ "windows_ip": format!("{PC_IP}:15101"), "security_key": KEY }],
    });
    std::fs::write(config_dir.join("config.json"), config.to_string()).unwrap();

    let messages = TcpListener::bind((PC_IP, 15101)).unwrap();
    let clipboard = TcpListener::bind((PC_IP, 15100)).unwrap();
    let mut wev = Running::start(Command::new("stdbuf").args(["-oL", "wev"]), false);
    wev.wait_for("xdg_toplevel");
    let daemon = Running::start(Command::new(env!("CARGO_BIN_EXE_daemon")).env("HOME", &home), true);
    let mut pc = Pc::accept(&messages, records);
    let status = || std::fs::read_to_string(config_dir.join("status.json")).unwrap_or_default();
    eventually("the status", || status().contains("\"connected\":true").then_some(()));

    // Control comes over: the mouse and the keyboard work.
    pc.send_words(PACKAGE_TYPE_MACHINE_SWITCHED, [0; 4]);
    for x in [30000, 32000, 34000] {
        pc.send_words(PACKAGE_TYPE_MOUSE, [x, 32768, 0, 0x200]);
        std::thread::sleep(Duration::from_millis(100));
    }
    wev.wait_for("motion");
    for flags in [0, 0x80] {
        pc.send_words(PACKAGE_TYPE_KEYBOARD, [0, 0, b'A' as u32, flags]);
    }
    wev.wait_for("sym: a ");
    let _ = wev.child.kill();

    // Text from Windows, here without a plain version, as some browsers'.
    let mut next = 5000;
    let html = RichText { text: String::new(), html: Some("<p>Živjo</p><p>svet</p>".into()), rtf: None };
    for mut package in build_clipboard_text_packages(&mut next, PC, &html.encode().payload) {
        pc.send(&mut package);
    }
    eventually("Windows' text", || (pasted("text/plain") == "Živjo\nsvet".as_bytes()).then_some(()));

    // Text to Windows. The first thing sent is this, not an echo of theirs.
    copy("text/plain", "Lep pozdrav, čšž".as_bytes());
    assert_eq!(pc.expect_text().text, "Lep pozdrav, čšž");

    // A file, then a big image: announced, asked for, pushed.
    let file = home.join("image plan.txt");
    std::fs::write(&file, b"contents").unwrap();
    copy("text/uri-list", format!("file://{}\r\n", file.display().to_string().replace(' ', "%20")).as_bytes());
    pc.expect(PACKAGE_TYPE_CLIPBOARD);
    assert_eq!(unpack_u32_le(&pc.expect(PACKAGE_TYPE_MACHINE_SWITCHED), 12), PC);
    assert_eq!(pc.fetch(&clipboard, records), ("/image plan.txt".to_string(), b"contents".to_vec()));
    let image: Vec<u8> = b"\x89PNG\r\n\x1a\n".iter().copied().chain((0..1_500_000u32).map(|i| (i * 7 % 251) as u8)).collect();
    copy("image/png", &image);
    pc.expect(PACKAGE_TYPE_CLIPBOARD);
    let (name, body) = pc.fetch(&clipboard, records);
    assert!(name == BIG_PATH_IMAGE_NAME && body == image);

    // The companion app starts: a folder and a file, both ways.
    let companion = TcpListener::bind((PC_IP, proto::COMPANION_PORT)).unwrap();
    let accept = || {
        let (s, _) = companion.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let read = s.try_clone().unwrap();
        let (writer, mut reader) = proto::open(s, read, KEY).unwrap();
        let hello: Hello = reader.read_json(proto::HELLO).unwrap();
        (writer, reader, hello)
    };
    let (mut control, mut from_bridge, hello) = accept();
    assert_eq!((hello.role.as_str(), hello.name.as_str()), ("copies", "omarchy"));
    daemon.wait_for("Connected to the companion");
    let folder = home.join("folder");
    std::fs::create_dir_all(folder.join("sub")).unwrap();
    std::fs::write(folder.join("sub/a.txt"), b"a").unwrap();
    copy("text/uri-list", &file_uris(&[&folder, &home.join(".local/share/omarchy-mwb-bridge/config.json")]));
    let offer: Offer = from_bridge.read_json(proto::CLIPBOARD_TO_WINDOWS).unwrap();
    let names: Vec<&str> = offer.files.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["folder/sub/a.txt", "config.json"]);
    let (_put, mut files, hello) = accept();
    assert_eq!((hello.op.as_deref(), hello.id), (Some("put"), Some(offer.id)));
    let got = home.join("got");
    std::fs::create_dir_all(&got).unwrap();
    proto::receive_files(&mut files, |h| Ok(got.join(h.index.to_string())), |_| {}).unwrap();
    assert_eq!(std::fs::read(got.join("0")).unwrap(), b"a");

    let offer = Offer { id: 77, files: ["photos/b.txt", "c.txt"].map(|n| FileInfo { name: n.into(), size: 1 }).to_vec() };
    control.write_json(proto::CLIPBOARD_TO_MAC, &offer).unwrap();
    let (mut get, _reader, hello) = accept();
    assert_eq!((hello.op.as_deref(), hello.id), (Some("get"), Some(77)));
    let sent: Vec<(PathBuf, String)> = offer.files.iter().map(|f| (folder.join("sub/a.txt"), f.name.clone())).collect();
    proto::send_files(&mut get, &sent, |_| {}).unwrap();
    let uris = eventually("the files from Windows", || {
        let uris = mwb_protocol::file_uri::parse_uri_list(&String::from_utf8_lossy(&pasted("text/uri-list")));
        (uris.len() == 2 && uris[0].ends_with("photos")).then_some(uris)
    });
    assert_eq!(std::fs::read(uris[0].join("b.txt")).unwrap(), b"a");
    assert!(uris[1].ends_with("c.txt"));

    // None of what came from Windows goes back as a copy.
    assert!(!mwb_protocol::net::wait_readable(from_bridge.get_ref(), Duration::from_millis(1500)).unwrap(), "an echo went to the companion");

    // Stopping the service hands control back.
    let mut daemon = daemon;
    // SAFETY: the daemon's own pid, which is still running.
    unsafe { libc::kill(daemon.child.id() as i32, libc::SIGTERM) };
    let back = loop {
        let package = pc.receive();
        assert!(!matches!(package[0], PACKAGE_TYPE_CLIPBOARD | PACKAGE_TYPE_CLIPBOARD_TEXT), "an echo went to Windows");
        if package[0] == PACKAGE_TYPE_NEXT_MACHINE {
            break package;
        }
    };
    assert_eq!((unpack_u32_le(&back, 12), unpack_u32_le(&back, 24)), (PC, PC));
    assert!(eventually("the daemon to stop", || daemon.child.try_wait().unwrap()).success());
    assert!(status().contains("Stopped"));
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
#[ignore = "needs a Wayland desktop of its own, see live-test/run.sh"]
fn the_daemon_works_with_v0_103() {
    session(true);
}

#[test]
#[ignore = "needs a Wayland desktop of its own, see live-test/run.sh"]
fn the_daemon_works_with_v0_102() {
    session(false);
}
