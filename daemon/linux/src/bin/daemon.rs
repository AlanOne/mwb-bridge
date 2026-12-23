// The real persistent daemon: holds a long-lived connection to Mouse
// Without Borders' message server, reconnecting automatically on drop, and
// feeds decoded Mouse/Keyboard packets into the Wayland injector. See
// PROTOCOL.md for the wire protocol this implements.

use std::io::{BufRead, BufReader};
use std::net::{Shutdown, TcpListener, TcpStream, ToSocketAddrs};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mwb_omarchy_bridge::clipboard::{self, ClipboardEvent, ClipboardShared, LocalCopy};
use mwb_omarchy_bridge::companion::{Copy, Link};
use mwb_omarchy_bridge::wayland_input::WaylandInput;
use mwb_protocol::big_path;
use mwb_protocol::channel::{Channel, Purpose, Role};
use mwb_protocol::clipboard_sync::too_old_to_send;
use mwb_protocol::config::{self, Config};
use mwb_protocol::mwb_protocol::*;
use mwb_protocol::reconnect::{next_delay, next_pc, RECONNECT_FIRST, RECONNECT_WORKED};
use rand::RngExt;

// Same message-server port MWB uses on every machine (BASE_PORT + 1). We
// listen here too so Windows' own outbound connection back to us (it
// expects a symmetric pair of sockets, one per direction, same as between
// two real MWB installs) succeeds instead of timing out — cosmetic only,
// since real Mouse/Keyboard forwarding already works over the connection we
// initiate; this side only needs to complete the handshake and stay open.
const LISTEN_PORT: u16 = 15101;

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

/// Set by SIGTERM and SIGINT (the service being stopped or restarted, or
/// Ctrl+C): the session hands control back to Windows, then it's over.
static STOPPING: AtomicBool = AtomicBool::new(false);

fn stopping() -> bool {
    STOPPING.load(Ordering::SeqCst)
}

/// Ends the process on SIGTERM and SIGINT, but gives the session a moment
/// to hand control back first.
fn stop_on_signals() {
    extern "C" fn on_signal(_: libc::c_int) {
        STOPPING.store(true, Ordering::SeqCst);
    }
    for signal in [libc::SIGTERM, libc::SIGINT] {
        // SAFETY: the handler only stores to an atomic.
        unsafe { libc::signal(signal, on_signal as *const () as libc::sighandler_t) };
    }
    std::thread::spawn(|| {
        while !stopping() {
            std::thread::sleep(Duration::from_millis(50));
        }
        // The main thread normally exits before this, but may be in the
        // middle of connecting or waiting to reconnect.
        std::thread::sleep(Duration::from_secs(1));
        std::process::exit(0);
    });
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
/// stream: prime, handshake, then receive until the socket errors or
/// closes, or the daemon is stopped. Shared by both the outbound client connection (which injects
/// decoded Mouse/Keyboard into Wayland, `wl = Some(..)`) and the inbound
/// listener side (which only completes the protocol so Windows sees a
/// healthy reverse connection, `wl = None` — nothing it sends there needs
/// forwarding anywhere). Returns (normally via `?`) on any I/O error so the
/// caller can reconnect/re-accept. `handshook` is set once the peer proves
/// it has the key, i.e. it's a PC we can work with.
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
    clipboard_rx: Option<(&Receiver<LocalCopy>, &Arc<Link>)>,
    shared: &ClipboardShared,
    handshook: &mut bool,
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
    // The idle inhibitor `keep_idle_off` holds, if any.
    let mut idle_inhibitor = IdleInhibitor::default();
    let mut ignored_before_handshake = false;
    let mut last_data = std::time::Instant::now();
    let mut invalid_count = 0u32;
    // Package types this loop ignores, logged once each, so new traffic
    // from Windows shows up in the log instead of vanishing.
    let mut unhandled_seen = std::collections::HashSet::new();
    // The machine whose input this one is getting (from its mouse packages
    // and MachineSwitched), until HideMouse: who to hand control back to
    // when the daemon is stopped.
    let mut controller: Option<u32> = None;

    loop {
        // If the cursor is here, hand it back first (at the middle of the
        // controlling PC's screen), or whoever is at that PC would be left
        // without one.
        if stopping() {
            if wl.is_some()
                && let Some(windows_id) = controller
            {
                let mut pkg = build_next_machine(next_clip_id, cfg.machine_id, windows_id, 32767, 32767, windows_id);
                channel.send_package(&mut stream, magic_number, &mut pkg)?;
                println!("[{role}] Handed control back to Windows.");
                // Let it switch before the connection closes.
                std::thread::sleep(Duration::from_millis(150));
            }
            return Ok(());
        }
        // Not before the handshake is done: what's copied here is only for
        // a PC that proved it has the key.
        if *handshook && let Some((rx, link)) = clipboard_rx {
            let mut latest = None;
            while let Ok(copy) = rx.try_recv() {
                latest = Some(copy); // coalesce rapid successive changes to the last one
            }
            if latest.is_some() {
                // Whatever an older copy still has waiting is stale now.
                shared.copied();
            }
            if latest.as_ref().is_some_and(|c| too_old_to_send(c.at)) {
                println!("[{role}] Not sending what was copied here while disconnected: that was a while ago.");
                latest = None;
            }
            let peer = stream.peer_addr()?;
            let copied_at = latest.as_ref().map(|c| c.at);
            let mut event = latest.map(|c| c.event);
            // A file copy the companion couldn't deliver: PowerToys then.
            let mut powertoys_only = false;
            if event.is_none()
                && let Some(paths) = link.take_failed()
            {
                println!("[{role}] The companion couldn't take the copy, sending it the PowerToys way.");
                event = Some(ClipboardEvent::Files(paths));
                powertoys_only = true;
            }
            match event {
                Some(ClipboardEvent::Text { payload, summary }) => {
                    let packages = build_clipboard_text_packages(&mut next_clip_id, cfg.machine_id, &payload);
                    channel.send_packages(&mut stream, magic_number, packages)?;
                    println!("[{role}] Sent {summary} to peer.");
                }
                Some(ClipboardEvent::Image(png_bytes)) => {
                    let len = png_bytes.len();
                    let packages = build_clipboard_image_packages(&mut next_clip_id, cfg.machine_id, &png_bytes);
                    channel.send_packages(&mut stream, magic_number, packages)?;
                    println!("[{role}] Sent clipboard image ({len} bytes) to peer.");
                }
                Some(ClipboardEvent::Files(paths)) if !powertoys_only && link.is_connected_to(peer) => {
                    let at = copied_at.unwrap_or_else(std::time::SystemTime::now);
                    link.send_copy(Copy { paths, number: shared.copied(), content: shared.latest_content(), at }, peer);
                }
                Some(ClipboardEvent::Files(paths)) => {
                    let (files, skipped) = big_path::split_sendable(paths);
                    for (path, reason) in &skipped {
                        println!("[{role}] Not sending {} to Windows: {reason}.", path.display());
                    }
                    // Windows' clipboard takes one received file per copy.
                    if let Some(first) = files.first() {
                        if files.len() > 1 {
                            println!("[{role}] {} files copied, only the first can be pasted on Windows without the companion app.", files.len());
                        }
                        shared.set_pending(big_path::file_item(first));
                        big_path::announce_big(&mut stream, &mut channel, magic_number, cfg.machine_id, shared.peer_machine_id())?;
                        println!("[{role}] Copied {}, announced to Windows.", first.display());
                    }
                }
                Some(ClipboardEvent::BigImage(path)) => {
                    shared.set_pending(big_path::image_item(&path));
                    big_path::announce_big(&mut stream, &mut channel, magic_number, cfg.machine_id, shared.peer_machine_id())?;
                    println!("[{role}] Announced a big clipboard image to Windows.");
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
            // A peer using a different security key looks exactly like this
            // (on v0.102): the connection opens, but nothing it sends
            // decrypts.
            invalid_count += 1;
            if invalid_count <= 3 {
                let hex: String = full.iter().map(|b| format!("{b:02x}")).collect();
                println!("[{role}] Undecryptable package #{invalid_count} (raw type {package_type}): {hex}");
            }
            if invalid_count == 5 {
                println!("[{role}] The peer's packages don't decrypt with our security key. Has it changed in PowerToys?");
                if role == "client" {
                    config::write_status(false, "", "Peer's packets don't decrypt — check the security key");
                }
            }
            continue;
        }
        // Nothing but the handshake counts until the peer has answered our
        // challenge (or, on v0.103+, said who it is): a replayed or redirected stream must not inject input.
        if !*handshook && !matches!(package_type, PACKAGE_TYPE_HANDSHAKE | PACKAGE_TYPE_HANDSHAKE_ACK) {
            if !ignored_before_handshake {
                println!("[{role}] Ignoring packages until the peer answers the handshake challenge.");
                ignored_before_handshake = true;
            }
            continue;
        }
        let src_id = unpack_u32_le(&full, 8);
        // Not on a connection made to us: that can be another PC's, with the
        // same key.
        if clipboard_rx.is_some() {
            shared.note_peer_machine_id(src_id);
        }

        match package_type {
            // On v0.103+ this only says who the peer is: it has already
            // proven the key, and an ack would end the connection.
            PACKAGE_TYPE_HANDSHAKE if channel.peer_is_proven() => {
                println!("[{role}] The peer identified itself.");
                if !*handshook && cfg.self_register && role == "client" {
                    announce_self(&mut stream, &mut channel, magic_number, cfg, &mut next_clip_id)?;
                }
                *handshook = true;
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
                if matched && !*handshook && cfg.self_register && role == "client" {
                    announce_self(&mut stream, &mut channel, magic_number, cfg, &mut next_clip_id)?;
                }
                *handshook |= matched;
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
                controller = Some(src_id);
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
                if unpack_u32_le(&full, 12) == cfg.machine_id {
                    controller = None;
                    if let Some(w) = wl.as_deref_mut() {
                        release_keys(w, &mut kb_state);
                    }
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
                let bytes = std::mem::take(&mut clipboard_buf);
                if let Some(kind) = clipboard_kind.take() {
                    clipboard::apply_small(kind, bytes, shared);
                }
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
                    if let Err(e) = clipboard::pull_from_windows(&cfg, peer_addr, &shared_for_pull, number) {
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
            PACKAGE_TYPE_CLIPBOARD_ASK => {
                // Windows wants the file or big image announced earlier. It
                // comes on the client connection only, as on the Mac.
                if unpack_u32_le(&full, 12) == cfg.machine_id && clipboard_rx.is_some() {
                    let post_action = unpack_u32_le(&full, 16);
                    println!("[{role}] Windows asked for what was copied here (post action {post_action}).");
                    let (cfg, shared, peer_addr) = (cfg.clone(), shared.clone(), stream.peer_addr().ok());
                    std::thread::spawn(move || {
                        if let Err(e) = clipboard::push_to_windows(&cfg, peer_addr, post_action, &shared) {
                            eprintln!("[big-send] Sending to Windows failed: {e}");
                        }
                    });
                }
            }
            PACKAGE_TYPE_MACHINE_SWITCHED => {
                if unpack_u32_le(&full, 12) == cfg.machine_id {
                    controller = Some(src_id);
                }
            }
            PACKAGE_TYPE_HELLO | PACKAGE_TYPE_BYEBYE | PACKAGE_TYPE_HEARTBEAT => {}
            _ => {
                if unhandled_seen.insert(package_type) {
                    println!("[{role}] (first package of unhandled type {package_type}, src {src_id}, des {})", unpack_u32_le(&full, 12));
                }
            }
        }
    }
}

/// Connects to `host:port`, trying each of its addresses for a few seconds:
/// one that doesn't answer (a PC that's asleep) takes Linux two minutes to
/// give up on by itself, with other PCs waiting for their turn.
fn connect(windows: &str) -> std::io::Result<TcpStream> {
    let mut last = std::io::Error::other(format!("{windows} has no address"));
    for addr in windows.to_socket_addrs()? {
        match TcpStream::connect_timeout(&addr, Duration::from_secs(4)) {
            Ok(stream) => return Ok(stream),
            Err(e) => last = e,
        }
    }
    Err(last)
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
    clipboard_rx: (&Receiver<LocalCopy>, &Arc<Link>),
    shared: &ClipboardShared,
    current_stream: &Arc<Mutex<Option<TcpStream>>>,
    handshook: &mut bool,
    connected: &mut Option<std::time::Instant>,
) -> std::io::Result<()> {
    println!("Connecting to {}...", cfg.windows_ip);
    config::write_status(false, "", "Connecting...");
    let stream = connect(&cfg.windows_ip)?;
    *connected = Some(std::time::Instant::now());
    set_socket_timeouts(&stream);
    // Input replies go one package at a time; don't let Nagle hold one back
    // behind a pending ACK.
    let _ = stream.set_nodelay(true);
    if let Ok(clone) = stream.try_clone() {
        *current_stream.lock().unwrap() = Some(clone);
    }
    let result = run_session(stream, Some(&mut *wl), "client", cfg, Some(clipboard_rx), shared, handshook);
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
fn run_server_listener(active: Arc<Mutex<Config>>, shared: ClipboardShared) {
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
                // The PC we're currently connected to (its security key).
                let cfg = active.lock().unwrap().clone();
                let shared = shared.clone();
                std::thread::spawn(move || {
                    if let Err(e) = run_session(stream, None, "server", &cfg, None, &shared, &mut false) {
                        eprintln!("[server] Session ended: {e}");
                    }
                });
            }
            Err(e) => eprintln!("[server] Accept error: {e}"),
        }
    }
}

fn main() {
    stop_on_signals();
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

    // Every Windows PC this machine can be controlled from; `active` is the
    // one currently connected to (or last tried), which the listeners below
    // answer with.
    let pcs = cfg.per_windows_pc();
    let active = Arc::new(Mutex::new(pcs[0].clone()));
    {
        let (active, shared) = (active.clone(), clipboard_shared.clone());
        std::thread::spawn(move || run_server_listener(active, shared));
    }
    {
        let (active, shared) = (active.clone(), clipboard_shared.clone());
        std::thread::spawn(move || clipboard::run_file_server_listener(active, shared));
    }
    {
        let shared = clipboard_shared.clone();
        std::thread::spawn(move || clipboard::run_clipboard_watcher(clip_tx, shared));
    }

    let current_stream: Arc<Mutex<Option<TcpStream>>> = Arc::new(Mutex::new(None));
    {
        let current_stream = current_stream.clone();
        std::thread::spawn(move || run_resume_watcher(current_stream));
    }

    let link = {
        let current_stream = current_stream.clone();
        let peer = move || current_stream.lock().unwrap().as_ref().and_then(|s| s.peer_addr().ok());
        Link::start(active.clone(), clipboard_shared.clone(), Box::new(peer))
    };

    let mut i = 0;
    let mut delay = RECONNECT_FIRST;
    loop {
        let pc = &pcs[i];
        *active.lock().unwrap() = pc.clone();
        let mut handshook = false;
        let mut connected = None;
        let result = run_client(pc, &mut wl, (&clip_rx, &link), &clipboard_shared, &current_stream, &mut handshook, &mut connected);
        if stopping() {
            config::write_status(false, "", "Stopped");
            return;
        }
        // A connection that worked for a while (cut by suspend or Windows
        // restarting its side) is retried at once; failing attempts back off.
        // Timed from when it connected: trying addresses that time out first
        // isn't a connection that worked.
        let worked = handshook && connected.is_some_and(|at: std::time::Instant| at.elapsed() >= RECONNECT_WORKED);
        delay = next_delay(delay, worked);
        if let Err(e) = result {
            eprintln!("Connection to {} ended: {e}. Reconnecting in {} ms...", pc.windows_ip, delay.as_millis());
            config::write_status(false, "", &format!("Disconnected: {e}. Reconnecting..."));
        }
        i = next_pc(i, pcs.len(), handshook);
        std::thread::sleep(delay);
    }
}
