# PowerToys Mouse Without Borders wire protocol (v0.98.1, encryption v0.102 and v0.103+)

Reverse-engineered entirely from Microsoft's own MIT-licensed source
(`microsoft/PowerToys`, module `MouseWithoutBorders`, tag `v0.98.1` — **not**
the `main` branch, which has a materially different, newer crypto scheme;
always check the exact installed version's source, don't assume `main`
applies). Validated end-to-end against a real Windows 11 PC running
PowerToys 0.98.1, hostname `WINPC`, machine ID `123456789`.

## Ports

MWB runs **two separate TCP servers**, not one:

| Port | Purpose |
|---|---|
| `BASE_PORT` (default `15100`) | Clipboard server (`AcceptConnectionAndSendClipboardData`) |
| `BASE_PORT + 1` (`15101`) | **Message server** — Handshake, Mouse, Keyboard, Heartbeat, Matrix, everything else |

This is completely undocumented anywhere and was the single biggest time-sink
in this investigation — every mouse/keyboard/handshake packet lives on
`BASE_PORT + 1`. Confirmed via a PowerToys debug dump showing
`"Tcp Server: AcceptConnectionAndSendClipboardData [::]:15100"` and
`"TCP listening on port: 15101"` as two distinct log lines.

## Encryption (PowerToys v0.103+)

Changed again in v0.103 (`AuthenticatedStream.cs`, PR #52944, read at
`v0.103.3551`). A v0.102 peer and a v0.103 one can't talk: Windows reads
v0.102's salt, finds no hello and resets the connection. Found live
2026-12-22, the morning PowerToys updated. The security key stays the same.

Setup, on both the message server and the clipboard server. Each side sends
its hello without waiting for the other's:

```
hello      = "MWB" 0x01 || channel (0 messages, 1 clipboard)
             || role (1 opened the TCP connection, 0 accepted it) || 32 random bytes
transcript = the client's hello || the server's hello           // 76 bytes
keys       = PBKDF2-HMAC-SHA512(security_key_utf8, transcript, iterations=100000, output_len=64)
```

The first 32 bytes of `keys` encrypt client to server, the last 32 server to
client. After that, everything travels in AES-256-GCM records:

```
record = length (u16, big-endian, at most 16384) || ciphertext || 16-byte tag
nonce  = 8 zero bytes || record number in that direction (u32, big-endian, from 0)
AAD    = the 2 length bytes
```

- **Record 0 is empty** in each direction and proves the key. A side whose
  peer's doesn't verify drops the connection. Windows gives the whole setup
  10 seconds.
- **A later empty record means "done sending".** Nothing may follow it.
- Records aren't packages: a package may come in one record with others, or
  split. Windows itself sends each package as one record.

What changed on top of it:

- **Message server:** each side sends exactly **one** `Handshake`, before
  anything else, for its `Src` and `MachineName` only. There's no challenge
  and no `HandshakeAck`: a `HandshakeAck`, or any further `Handshake`, ends
  the connection. The packages after that are unchanged, magic number and
  checksum included.
- **Clipboard server:** after the two handshake packages, the side that
  *receives* the data sends its empty record, and the sender waits for it.
  Then come the 1024-byte header and exactly the announced number of bytes,
  **without padding**, and the sender's empty record. Windows discards a
  transfer without it. The side that accepted the connection always answers
  with `Clipboard` (69): a `ClipboardPush` from it is refused.

**Telling the versions apart.** Both send first, so `Channel::open` peeks at
the peer's first 4 bytes before sending anything: `MWB\x01` is v0.103+,
anything else is the random salt of v0.102. `daemon/protocol/src/channel.rs`
covers both and the callers only see the differences listed above.

The test vector in `channel.rs` was made by running Microsoft's own
`AuthenticatedStream.cs`, which compiles unchanged outside PowerToys (it only
needs an `Encryption.MyKey`), so it can also play Windows in a local test.

## Encryption (PowerToys v0.102)

Still used by a PC on v0.102 and, on any version, by the companion link.

Changed in PowerToys v0.102 (`Encryption.cs`, PRs #48742 and #49600). The
v0.98.1 scheme this bridge was first built against (fixed salt =
UTF-16LE of `"18446744073709551615"`, fixed IV = its first 16 ASCII bytes,
50,000 PBKDF2 rounds, no cleartext header) is **not** accepted by v0.102:
a v0.98.1-style client connects, gets a reply, but nothing either side sends
decrypts, and Windows drops the socket after ~30-60 s. Found live
2026-11-04, right after a PowerToys update, with an unchanged security key.

Each TCP direction is its own stream with its own key:

```
header = 16 random bytes salt || 16 random bytes IV     // sent in CLEARTEXT
key    = PBKDF2-HMAC-SHA512(security_key_utf8, salt, iterations=100000, output_len=32)
```

AES-256-CBC, one continuous cipher stream per TCP direction (CBC chaining
continues across the *entire* connection lifetime, not reset per packet —
a single `CryptoStream` wraps the socket for as long as it's open), chained
from that direction's IV. Our outgoing key comes from our salt, our incoming
key from the peer's salt, so the two directions use different keys.

Sequence per direction, immediately on connect (`SocketStuff`'s lazily
created `EncryptedStream`/`DecryptedStream`, then
`Common.SendOrReceiveARandomDataBlockPerInitialIV`):
1. 32-byte cleartext header (salt, IV).
2. 16-byte encrypted "priming" block (random, discard). **Miss it and every
   later byte is shifted by one block and looks like garbage.**
3. Real packets begin.

Windows may write its header before or after reading ours, so always write
ours (header + priming) first, then read theirs — `open_encrypted_stream`.
Applies to both the message server (15101) and the clipboard server (15100).

**Derivations are cached.** One PBKDF2 derivation takes about 30ms
(measured in a release build on the Mac), and each connection needs two.
The bridges (and the companion, on its own link) keep one salt per security
key for the life of the process and draw only a fresh IV per connection,
which is all CBC needs; nothing on the Windows side checks the salt for
reuse. The peer's keys are cached by salt, which pays off on the companion
link, where both ends reuse their salt: after the first connection, neither
side derives anything. Windows' MWB draws a new salt per connection, so
its half is still derived each time. `Get24BitHash` is cached per key too.

The magic number (`Get24BitHash` below) is unchanged: still 50,000 SHA-512
rounds over the key string.

## Packet framing

Fixed-size packets: `PACKAGE_SIZE = 32` bytes (most types) or
`PACKAGE_SIZE_EX = 64` bytes ("big" packages — see below). Always a multiple
of the 16-byte AES block size, so `PaddingMode.Zeros` on the .NET side never
actually adds padding in practice.

**Checksum/magic packing** (applies to the first 32 bytes only, even for a
64-byte package):

```
magicNumber = Get24BitHash(security_key)     // see below, computed once at startup

// On send:
byte[3] = (magicNumber >> 24) & 0xFF
byte[2] = (magicNumber >> 16) & 0xFF
byte[1] = sum(byte[2..32)) & 0xFF            // wrapping byte sum, includes byte[2] and byte[3] themselves

// On receive: verify byte[3..4] and byte[1] the same way, THEN zero
// byte[1], byte[2], byte[3] before treating byte[0] as a clean PackageType.
```

`Get24BitHash(key)` (used both for the magic number above, and unrelated to
the AES key derivation — a completely separate hash):

```
bytes[32] = key's characters truncated to a byte each (ASCII-safe: this is
            what CreateRandomKey()'s charset always produces), zero-padded
hash = SHA512(bytes)
repeat 50000 times: hash = SHA512(hash)      // 50001 total SHA512 rounds
magicNumber = (hash[0] << 23) | (hash[1] << 16) | (hash[63] << 8) | hash[2]
```

Verified byte-for-byte against a real PowerToys debug dump's
`magicNumber = 186073743` field (== `0x0b17428f`, exactly what this formula
produces for the real security key).

## DATA struct layout (byte offsets, little-endian)

A C# `[StructLayout(Explicit)]` union. Same layout for both 32- and 64-byte
packages; bytes 32-63 only exist/matter for "big" packages.

| Offset | Field | Notes |
|---|---|---|
| 0 | Type (1 byte used) | `PackageType` enum value; bytes 1-3 are checksum/magic on the wire, zeroed after validation |
| 4 | Id (u32) | sequence id, used for dedup on the receive side |
| 8 | Src (u32) | sender's machine ID — **see gotcha below** |
| 12 | Des (u32) | destination machine ID, or `ID.ALL` (255) to broadcast |
| 16 | Machine1 (u32) | Handshake: random challenge value. Mouse: X. Keyboard: unused (always 0 in observed traffic). |
| 20 | Machine2 (u32) | Handshake: random challenge value. Mouse: Y. Keyboard: unused. |
| 24 | Machine3 (u32) | Handshake: random challenge value. Mouse: WheelDelta. **Keyboard: wVk** (verified against real traffic — NOT offset 16 as originally assumed from reading the struct field order; the union's Keyboard fields apparently line up with Mouse's WheelDelta/dwFlags slots, not its X/Y slots). |
| 28 | Machine4 (u32) | Handshake: random challenge value. Mouse: dwFlags (raw Win32 `WM_*` constant). **Keyboard: dwFlags** (`WM.LLKHF.*` — bit 0x80 = key-up, matching `LLKHF_UP`). |
| 32-63 | MachineName | 32 bytes, space-padded (`PadRight(32, ' ')`), only present for "big" packages |

`ID.NONE = 0`, `ID.ALL = 255`. Any other `u32` is a valid machine ID — real
machines use large effectively-random-looking persisted values (e.g. real
`WINPC` = `123456789`).

### "Big" packages (get the extra 32-byte MachineName half)

`Hello(3)`, `Awake(21)`, `Heartbeat(20)`, `Heartbeat_ex(51)`, `Handshake(126)`,
`HandshakeAck(127)`, `ClipboardPush(79)`, `Clipboard(69)`, `ClipboardAsk(78)`,
`ClipboardImage(125)`, `ClipboardText(124)`, `ClipboardDataEnd(76)`, or any
type with the `Matrix` (128) bit set. Everything else (`Mouse=123`,
`Keyboard=122`, `Hi=2`, `ByeBye=4`, ...) is a plain 32-byte package.

### Mouse packet: dwFlags is the raw `WM_*` message, WheelDelta doubles as XBUTTON-which

Confirmed 2026-09-10 by reading real MWB's `InputHook.cs`/`WM.cs` (`v0.98.1`) directly, after Alan
found his MX Master 3's extra side buttons weren't registering. `MouseHookProc` applies **no
message-type filtering** at all beyond a couple of unrelated `WM_LBUTTONUP`-skip special cases —
every `WH_MOUSE_LL` message reaches the wire, including `WM_XBUTTONDOWN`/`WM_XBUTTONUP` (0x20B/
0x20C — standard side/back-forward buttons) and `WM_MOUSEHWHEEL` (0x20E — horizontal tilt-scroll).
None of these were ever an MWB-side limitation.

The non-obvious part: `hookCallbackMouseData.WheelDelta` (this repo's Machine3/`m3`) is set from
`HIWORD(MouseData)` for **every** mouse message, not just `WM_MOUSEWHEEL` — real source comment:
"Use WheelDelta to store XBUTTON1/XBUTTON2 data." So for `WM_XBUTTONDOWN`/`UP`, that same field
carries *which* extra button fired (`XBUTTON1=1`, `XBUTTON2=2`), per the Win32
`MSLLHOOKSTRUCT.mouseData` contract — not a dedicated field, just double duty on the wheel slot.
This daemon maps `m3==2` to `BTN_EXTRA` (0x114) and anything else to `BTN_SIDE` (0x113), the
conventional Linux evdev back/forward codes.

**A real vendor-driver edge case, not confirmed either way**: if a mouse has a button beyond the
two standard side buttons (e.g. Logitech's dedicated "Gesture Button" on the MX Master line, used
for Options/Options+'s modal flick-gesture feature), `WH_MOUSE_LL` only ever sees the fixed set of
standard Win32 mouse messages — a vendor button not mapped to one of those (handled instead via
the vendor's own HID++-level driver software) would be invisible to real MWB too, not just this
reimplementation. Same class of limitation as the native `Win+L` finding under **Locking both
machines** below.

### Scroll units: Wayland's `axis` value is not Windows' `WHEEL_DELTA`

Confirmed 2026-09-10 by reading `wlr-virtual-pointer-unstable-v1.xml` directly (Alan reported one
wheel notch scrolling far too much). Windows reports one wheel "click" as `WHEEL_DELTA = 120`,
carried as `WheelDelta` (Machine3) for `WM_MOUSEWHEEL`/`WM_MOUSEHWHEEL`. The wlr-virtual-pointer
protocol's `axis` request, though, documents its `value` as "length of vector in touchpad
coordinates" — a real wheel's libinput driver reports roughly **15** per click in that same unit,
nothing like 120. Forwarding Windows' raw value straight through (this daemon's original
behavior, since the first mouse-wheel implementation) overscrolled by roughly 8x. Fixed with a
`120 -> 15` baseline conversion in `daemon.rs` (`SCROLL_UNITS_PER_WHEEL_CLICK`), plus a
`scroll_speed` config multiplier (default `1.0`) on top for per-device/per-taste tuning — see
README's **Config files** section.

## PackageType enum

```
Invalid=0xFF  Error=0xFE
Hi=2  Hello=3  ByeBye=4
Heartbeat=20  Awake=21  HideMouse=50  Heartbeat_ex=51  Heartbeat_ex_l2=52  Heartbeat_ex_l3=53
Clipboard=69  ClipboardDragDrop=70  ClipboardDragDropEnd=71  ExplorerDragDrop=72
ClipboardCapture=73  CaptureScreenCommand=74  ClipboardDragDropOperation=75
ClipboardDataEnd=76  MachineSwitched=77  ClipboardAsk=78  ClipboardPush=79
NextMachine=121  Keyboard=122  Mouse=123  ClipboardText=124  ClipboardImage=125
Handshake=126  HandshakeAck=127
Matrix=128  MatrixSwapFlag=2  MatrixTwoRowFlag=4   // OR'd with 128, not standalone values
```

## Handshake sequence (v0.102; for v0.103+ see its encryption section)

Symmetric — **both sides do this to each other independently**, right when
the connection is established (as the very first thing `MainTCPRoutine`
does, before it ever tries to read anything):

1. Build a Handshake packet: `Type=126`, `Src=<your own real machine ID —
   never 0>`, `Des=0`, `Machine1..4=<4 fresh random u32s>`,
   `MachineName=<your name, space-padded>`.
2. Send it **10 times** (verified: real PowerToys does exactly this,
   presumably historical redundancy from a less-reliable transport; harmless
   over TCP, the peer just processes it 10 times and ACKs 10 times).
3. Locally bit-flip your own copy of Machine1-4 (`~Machine1` etc.) — this is
   what you'll compare an incoming ack against.
4. Now enter the receive loop. Two things can arrive:
   - **A `Handshake` from the peer**: reply with `HandshakeAck` — same
     packet, `Type=127`, `Src=<your own ID>`, `Machine1..4` = the *peer's*
     values bit-flipped, `MachineName=<your name>`.
   - **A `HandshakeAck` from the peer**: verify its `Machine1..4` equals
     *your* locally-flipped values from step 3. If they match, the peer is
     now `SocketStatus.Connected` and `TcpSk.MachineId` gets set to
     whatever `Src` was on the packet that first got you to this success
     path.

### Critical gotcha: `Src` must never be `ID.NONE` (0)

The real code has `if (data.Src == ID.NONE) data.Src = Common.MachineID;` as
an automatic fallback in `TcpSend` — meaning the real app *never* actually
sends `Src=0`, even though it's tempting to leave it as a "don't care" value
when building packets by hand. **Sending `Src=0` in the Handshake means
Windows registers your `TcpSk.MachineId` as literally 0** — the handshake
still cryptographically succeeds (magic/checksum/challenge all validate
fine, "Connected to new machine X" toast fires, the machine gets added to
`MachinePool`), but every subsequent lookup that matches by machine ID
(`IsConnectedTo`, routing decisions for Mouse/Keyboard forwarding) will never
find you, since nothing else has ID 0. This produced a very convincing
false "it's basically working" signal — successful handshake, visible toast,
zero actual input forwarding — that took a long time to trace back to this
one field. **Always send a real, non-zero, non-255 machine ID as `Src` in
every packet**, not just the first one.

## What's confirmed working (this repo, tested end-to-end against a real PC)

- Full crypto (key/IV derivation, priming block, continuous CBC chaining).
- Full packet framing (checksum, magic number, big-package second half).
- Full handshake, both directions, byte-for-byte validated including the
  challenge-response match.
- `Common.MachineID`-style real ID usage (after fixing the `Src=0` bug).
- **Real Mouse and Keyboard forwarding, both directions of trust** (edge-
  crossing *and* the `Ctrl+Alt+F1`-style hotkey switch), fully working
  end-to-end: cursor movement, left/right/middle clicks, extra side buttons
  (a mouse's back/forward), vertical and horizontal scroll wheel (correctly
  scaled — see below), and typing (including modifier keys) all land
  correctly on the Linux side. See below for what it actually took to get
  here — none of it was in the wire protocol.
- **Clipboard sync, both directions, text and images, both size paths**
  (see below) — plain text and clipboard images (screenshots, "copy image"
  with no file involved) both sync automatically either direction, small
  ones inline and larger ones (screenshots routinely exceed the small-path
  threshold) over the big-path connection.
- **File copy/paste, Windows -> Omarchy** (big-path, see below) —
  copying a file on Windows lands as a real, pasteable clipboard entry
  here. The reverse direction goes by `ClipboardAsk` (see that section):
  confirmed live with a file dragged from the Mac, on Linux only against a
  stand-in so far.
- **v0.103's encryption**, input on both builds (the Mac 2026-12-22, Linux
  2026-12-23).
- **Locking both machines** via MWB's own `HotKeyLockMachine` double-tap
  (see below) — no new packet type, just recognizing a distinctively fast
  Keyboard-packet burst.

## Locking both machines (`HotKeyLockMachine`)

Real MWB's own lock-both-machines feature, confirmed from source
(`InputHook.cs:539-575`) and live-tested end-to-end. A **single** press of
the configured combo (`Setting.Values.HotKeyLockMachine`, default
`Ctrl+Alt+Win+L`) just forwards normally — no lock, no broadcast. A
**double-tap** (within 500ms) does this instead:

```
MachineStuff.SwitchToMultipleMode(true, true);  // Des = ID.ALL for what follows
foreach key in combo: KeyboardEvent(key, down)  // all down, back-to-back
foreach key in combo: KeyboardEvent(key, up)    // all up, back-to-back
MachineStuff.SwitchToMultipleMode(false, true);
LockWorkStation();                              // then locks itself
```

`KeyboardEvent` is the *exact same function* that sends real forwarded
keystrokes as ordinary `PackageType.Keyboard` packets — there's no
dedicated lock packet type at all (the full enum was re-checked; nothing
was missed). The distinguishing feature is timing: this synthetic burst
has near-zero gaps between each key, something no natural chord press can
produce (a human pressing even a 2-key combo has real, non-zero timing
between the keys). The physical keystrokes of the double-tap itself never
reach the wire at all — `ProcessHotKeys` returns `false` for the hotkey
match, meaning Windows' global low-level hook consumes them before the
normal per-key forwarding path ever sees them; only the synthetic burst
above is what actually arrives.

This repo's `LockComboDetector` (`daemon.rs`) watches the last few Keyboard
packets' `(vk, pressed, arrival-time)` and fires once it's seen `Win`-down,
`L`-down, `Win`-up, and `L`-up all within a 150ms window, running
`omarchy-system-lock` (the same command Omarchy's own idle-service uses)
when it does. Deliberately checks only for `Win`+`L` being present, not the
full configured combo — matches whatever `HotKeyLockMachine` actually is as
long as it includes those two, without needing to know the exact value.

**Windows' own native `Win+L` cannot be used for this at all — confirmed by
testing it directly.** A genuine rapid double-press of `Win+L` produced
*zero* signal: no Keyboard packets for either key showed up on the wire.
`Win+L` is a Windows-reserved shortcut handled by the OS almost instantly,
before any third-party low-level hook (PowerToys' included) gets a chance
to register a second press within the window — the machine is already
locked by the time a "double-tap" could even be counted. `MWB` has zero
other awareness of the local machine's lock state (no
`SessionSwitch`/`WTSRegisterSessionNotification` anywhere in the module) —
this hotkey path is the *only* signal it ever produces, so there's no
other way to detect a `Win+L`-configured lock. Setting
`HotKeyLockMachine` to anything else PowerToys doesn't share with the OS
(`Ctrl+Alt+Win+L`, the classic default, confirmed working) sidesteps this
entirely, since PowerToys' own hook can then fully own the combo.

## Clipboard sync

Researched from the actual `MouseWithoutBorders` module source (`Clipboard.cs`,
`FormHelper.cs`) at the same `v0.98.1` tag everything else here was verified
against — not guessed from the `PackageType` enum names.

### Two completely different paths, chosen by size

- **Small path** (payload under `MAX_CLIPBOARD_DATA_SIZE_CAN_BE_SENT_INSTANTLY_TCP`
  = 1MB): the machine whose clipboard changed immediately broadcasts the data
  as a sequence of `ClipboardText`/`ClipboardImage` packages (`Des = ID.ALL`)
  followed by one `ClipboardDataEnd`, all over the **existing message-server
  connection** (port 15101 — the same one Mouse/Keyboard already use). Pure
  push, no announce/ask step. **This is what's implemented here, both
  directions.**
- **Big path** (≥1MB, or a normal file copy/paste — not drag-and-drop, see
  below): sender broadcasts a small "beat" (`Clipboard=69`, `Des=ID.ALL`, no
  other payload — `Common.SendClipboardBeat`) over the message server
  announcing data is available; the actual bytes go over a **separate,
  fresh clipboard-server connection** (`BASE_PORT`/15100), framed as a
  1024-byte `"{size}*{filename}"` header followed by a raw byte stream —
  not chunked into 32/64-byte DATA packages at all. **Implemented for
  files, Windows -> Omarchy direction only** — see below for both the
  wire details and why the reverse direction doesn't work against a real,
  unmodified PowerToys install.

### Small-path framing

- Package type `ClipboardText = 124` (or `ClipboardImage = 125`), sent as
  64-byte "big" packages, terminated by one 64-byte `ClipboardDataEnd = 76`
  package (empty payload).
- **Chunk size is 48 bytes** (`Clipboard.cs`'s `DATA_SIZE`), not the 32-byte
  `MachineName` region "big package" would suggest — bytes 16-63 of the
  64-byte package are one contiguous 48-byte raw-data region, repurposing what
  would normally be `Machine1`-`Machine4` + `MachineName` for every other big-
  package type. Only bytes 0-15 (Type + checksum/Id/Src/Des) keep their usual
  meaning. Receiver concatenates the 48-byte chunk from every `ClipboardText`/
  `ClipboardImage` package (in arrival order) until `ClipboardDataEnd` arrives.
  A package of any *other* type can legitimately arrive mid-transfer (it's
  still just one shared connection) — don't assume the stream is exclusively
  clipboard packets while accumulating.

### Text encoding — the part most likely to get skipped

The payload is **not** just raw UTF-16 text:

1. Build a string: `"TXT" + <plain text> + SEP`, optionally followed by
   `"RTF" + <rtf text> + SEP` and `"HTM" + <html text> + SEP` if those clipboard
   formats are also present. `SEP` is the **literal string**
   `"{4CFF57F7-BEDD-43d5-AE8F-27A61E886F2F}"` (a GUID-shaped constant, not
   parsed as one, hardcoded identically on both ends).
2. UTF-16LE-encode the whole thing (`ASCIIEncoding.Unicode` in .NET **is**
   UTF-16LE despite the name).
3. Raw-DEFLATE-compress it (`DeflateStream` — **no zlib/gzip header or
   checksum**, matches Rust's `flate2::{read,write}::Deflate{En,De}coder`
   without any wrapper).
4. Chunk the compressed bytes per the framing above.

`RichText` (`rich_text.rs`) does this both ways, for both bridges:
`RichText::decode` for what Windows sends, and `RichText::encode` for the
payload that `build_clipboard_text_packages` chunks. The Mac sends and
applies all three formats, Linux only the plain text. Details that matter:

- The `HTM` fragment is Windows' CF_HTML (`Version:0.9`, then `StartHTML`,
  `EndHTML`, `StartFragment` and `EndFragment` as **byte** offsets into the
  UTF-8 text, then a document with `<!--StartFragment-->` and
  `<!--EndFragment-->` around the copied part). Windows puts what it
  receives on the clipboard as it is, so it has to be valid. What Windows
  sends is read by those comments, since the offsets don't survive being
  turned into UTF-16.
- Excel's copied part starts inside its `<table>`, and is styled by that tag
  and a `<style>` in the head, so both are put back around it.
- `RTF` is bytes in a code page to Windows and a string on the wire, so
  anything outside ASCII is written as `\u` escapes, each in a `{\uc1...}`
  group of its own.
- A Windows copy can come as `HTM` alone (seen from a browser); its text is
  taken from the HTML then.
- Formatting is left out when the compressed payload would be over 256 KB
  with it (first the RTF, then the HTML), as it shares the connection with
  the input. Text over 1 MB goes without from the start. Those limits are
  this repo's own.

There's also a 20MB cap on the input string
(measured before compression) on real MWB's sending side, separate from the
1MB small/big-path threshold (measured on compressed bytes) — not enforced
here since nothing this size fits the small path anyway.

### Both directions, and how the reverse one avoids echo loops

Outbound (Omarchy -> Windows): `run_clipboard_watcher` (`linux/src/clipboard.rs`) looks
at the clipboard each time `wl-paste --watch` reports a change (its command,
`sh -c 'cat >/dev/null; echo'`, has to drain the contents `--watch` pipes to
it, or the copying app's write fails), falling back to polling every 500ms
while that can't run, and forwards genuinely new content into an `mpsc`
channel. That channel is drained (keeping only the
latest value, coalescing rapid successive changes) once per iteration of the
**client**-role connection's receive loop, right before it blocks on the next
read — not from a separate writer thread, since a second thread encrypting
and writing to the same socket would need to share (and carefully order
around) the single continuous CBC write-chain that connection's outbound
direction already owns; funneling everything through the one thread that
already holds it sidesteps that entirely. Only the client-role connection
checks this channel (the reverse-listener connection is cosmetic — see
"Ports" above), so there's no ambiguity about which of our two sockets a
locally-detected change goes out on. That read used to block until *some*
packet arrived from Windows, which was assumed to happen often; it doesn't
for an inactive machine, which only gets a heartbeat every 1 or 5 minutes
(`frmScreen.cs`), so a copy made just before switching away could wait that
long. Both builds now wait for data with `poll` and a 50ms timeout instead
(`mwb_protocol::net::wait_for_package`), draining the channel on every
wake-up, and rely on TCP keepalive (`net::keep_session_alive`, on both the
outbound and the reverse connection) rather than a read timeout to notice a
dead peer. A read timeout can't be used for this: it could cut a package in
half and break the decryption chain, and `poll` never trips it anyway. As a
fallback the wait itself gives up once nothing has arrived for
`SOCKET_TIMEOUT` (5 minutes), the old read timeout's behavior. Once the
first byte of a package is there the rest is read with a blocking
`read_exact`, so a peer dying mid-package is caught by keepalive, not by
the 50ms tick.

Applying Windows' clipboard to the Linux clipboard, then having our own poll
loop immediately notice that same content moments later and try to bounce it
right back, is a real risk with two independently-polled clipboards feeding
one one connection. Guarded by recording what is about to be applied
(`mwb_protocol::clipboard_sync::Synced`, shared between the receive and
watcher sides, and locked while it's being written) and skipping a send when the watcher finds exactly that. It
only counts as the echo the first time and for 5 seconds after: copying the
same thing again later is a new copy, since Windows may have moved on.

Each outgoing package needs its own distinct, incrementing `Id` — the DATA
struct's own doc comment for that field ("used for dedup on the receive
side") means repeating one value across every chunk (harmless for receiving,
where nothing here dedups) risks the *sender* (real MWB) side dropping
later chunks as duplicates of the first.

### Gotchas

- **Real MWB refuses to apply incoming clipboard data while at its own lock
  screen or screensaver desktop.** This repo deliberately does *not* mirror
  that — matches the project's general stance that KVM forwarding should work
  through an Omarchy lock (see the removed screen-lock "Known bugs" entry).
- **1-second debounce and same-content dedup on real MWB's sending side** —
  not reproduced here; this repo's own 500ms poll interval combined with a
  plain equality check against the last-seen value serves the same practical
  purpose without needing an explicit timer.
- Image handling is a fully separate, independently-switchable code path on
  the sender (same chunking, but `Type = ClipboardImage`, raw bytes, no
  compression, no text-format tagging) — confirmed safe to implement text
  first and images later without touching this logic (and later actually
  done that way — see below).

### Clipboard images: simpler than text, but routinely needs the big path too

Confirmed from source (`Clipboard.cs`'s `CheckClipboardEx`): the wire
payload for `ClipboardImage` is `Clipboard.GetImage()`'s bytes re-encoded
via `image.Save(stream, ImageFormat.Png)` — **a plain, complete PNG file,
verbatim, no tag/SEP wrapper and no compression** (GDI+'s PNG encoding is
already compressed; layering DEFLATE on top the way text does would just
waste time for no size benefit). Receipt is equally direct:
`Image.FromStream(stream)` followed by `Clipboard.SetImage(image)` — no
custom parsing. This repo's `apply_incoming_clipboard_image`/outbound send
path mirrors this exactly: pipe the accumulated/read bytes straight to/from
`wl-copy`/`wl-paste --type image/png`, no encode or decode step at all.

**The same size split applies as text, using the identical size check** —
`CheckClipboardEx` builds the PNG bytes first, *then* runs the same
`byteData.Length < MAX_CLIPBOARD_DATA_SIZE_CAN_BE_SENT_INSTANTLY_TCP`
(1MB) test used for text, with no image-specific threshold. Real
screenshots routinely exceed 1MB at normal resolution, so a small-path-only
implementation would work for tiny crops and silently do nothing for a
typical full-screen capture — this repo wires images into **both** paths:
small (the existing `ClipboardText`-style chunking, generalized into a
shared `build_clipboard_chunk_packages` helper in `mwb_protocol.rs`) and
big (the existing file-transfer connection, reused by tagging the
1024-byte header's `name` field with the literal string `"image"` — the
exact placeholder real MWB itself sends in this case instead of a real
filename — which this repo's receive side checks for to decide "apply as
image bytes" instead of "write to a named file"). Verified end-to-end,
both directions, both paths, including a 2MB screenshot correctly landing
via the big path as real image bytes on the clipboard, not a stray file.

### Big path (file transfer): what's implemented, and two real bugs found live

**Outbound (to Windows) never triggers a pull, on either platform**
(solved, see the end of this paragraph)**.**
Reproduced independently from the macOS build on 2026-09-29: two big-path
image announcements (beat, then `HideMouse` + `MachineSwitched`), zero
connections from Windows to port 15100. Since a different OS and network
stack hit the identical wall, the cause is almost certainly on the Windows
side (some precondition in real MWB's pull logic this bridge doesn't meet),
not anything Linux-specific. (Solved since: Windows asks us to push
instead, see the ClipboardAsk section, and both builds do. The macOS build now sends a big
image as a downscaled small-path copy at once, then offers the full-size
PNG over the big path, which replaces it when Windows fetches it.)

**On Linux, only "copy a file, paste it elsewhere" is implemented — not
drag-and-drop** (the macOS build has both directions, see "File
drag-and-drop" below). Real MWB has two separate trigger paths that both
end up at the same big-path transfer mechanism: a normal file copy
(`Clipboard.cs`'s `CheckClipboardEx`, `isFilePath` branch) and actual
drag-and-drop (`DragDrop.cs`). The Win32 helper window in `DragDrop.cs`
only matters on the machine where the drag *starts*; the packages it
exchanges are plain and replicable, as the macOS build shows. Folders aren't
supported either (real MWB itself refuses them, telling the user to zip
first), and only one file at a time (real MWB's own transfer code only
ever handles a single `LastDragDropFile`, never a multi-file selection —
without the companion the bridges match that by sending the first file they
can).

**Clipboard-server handshake, in full** (v0.102; v0.103+ adds end markers,
see its encryption section): same AES/priming-block scheme as the message server, on its own fresh connection with its own fresh
IV/chain state. Then a 64-byte handshake package — but **this one has no
checksum/magic-number scheme at all**, unlike the message server's
Handshake/HandshakeAck. Confirmed the hard way: `finalize_send_buf`
(which writes checksum/magic bytes into positions 1-3) was called on it
in an early version of `pull_file_from_windows`/`serve_file_to_peer`.
Since `PackageType.Type` marshals as a full 4-byte little-endian int on
the C# side (`Id` sits at `FieldOffset(sizeof(PackageType))` == 4, same
struct layout already documented above), those checksum bytes landed in
what Windows reads as the *upper 24 bits of the same Type field* —
corrupting it into a value matching neither `Clipboard` (69, "I'm
pulling") nor `ClipboardPush` (79, "I'm about to push the bytes"). The
connection read fine and Windows replied with its own well-formed
handshake either way, but then closed without ever sending the header,
surfacing as a real Windows toast: `"Clipboard connection rejected:
Unknown: [ip]:port/id"`. **Fix: send the raw handshake bytes unmodified**
— no `finalize_send_buf` call for this specific package type, in either
direction.

**The file-transfer header's filename is a full Windows path**
(`C:\Users\Alan\...\file.txt`), not just a basename. `std::path::Path`
only recognizes `/` as a separator on Linux — `Path::new(windows_path)
.file_name()` returns the *entire* backslash-laden string as one
component, confirmed live (a received file landed named literally the
full Windows path). Split on both `/` and `\` manually instead
(`safe_file_name` in `protocol/src/big_path.rs`) rather than relying on `Path`.

**Names Windows takes for clipboard data.** Windows' receiver
(`Clipboard.cs`'s `ReceiveAndProcessClipboardDataCore`) treats any header
name *starting with* `image` or `text` (any case) as clipboard data, before
it keeps only `Path.GetFileName` of a real file's name. So a file sent
under its bare name `image001.png` or `Text notes.txt` arrives as nothing.
Real MWB never hits this because it sends a full path. The bridges send
`/` plus the base name (`file_header_name`): `GetFileName` splits on `/`
as well as `\`, so only the base name is left.

**Big text from Windows.** Text that deflates to 1MB or more goes the big
path with the literal name `text` (`SocketStuff.SendClipboardData`: header
`{len}*text`), and its body is the small path's own payload: raw-DEFLATE
UTF-16LE with `TXT`/`RTF`/`HTM` fragments. Since Windows sends its
`MemoryStream`'s whole buffer (`GetBuffer`), the deflate data is followed
by zeros, which inflating ignores. The bridges apply it as clipboard text
(`BIG_PATH_TEXT_NAME`), not as a file named `text`.

**How Windows ends a body.** A file is followed by 1..=32 zero bytes
(`SendFileEx`: `32 - size % 32`, a full 32 when the size is already a
multiple), but clipboard text and images by `size % 32` zero bytes
(`SendData`). And everything goes through a `CryptoStream` that is never
flushed with its final block before the socket closes, so a last partial
16-byte block never leaves Windows. In practice clipboard bodies are whole
`MemoryStream` buffers, whose length is a multiple of 256, so neither
quirk loses data, but the reader (`read_pulled_body`) doesn't count on
that: it reads up to the next multiple of 32, accepts the connection
closing early once the body's size is in, and then reads off whatever
tail is left, so closing doesn't reset the connection under Windows.

**Text before images.** When a copy holds both, real MWB sends the text
(`FormHelper.cs` checks `ContainsText` before `ContainsImage`). The
bridges do the same, except that a lone URL next to an image (how browsers
copy an image) sends the image (`text_wins_over_image`).

**Reuse the live message-server connection's peer IP for the file-pull
connection** rather than re-resolving the configured hostname
independently — a fresh DNS/mDNS resolution can non-deterministically
pick a different address on a dual-stack network. Wasn't the actual root
cause of the "Unknown" rejection above (that was purely the checksum
bug), but a real correctness issue in its own right: worth eliminating
the possibility of the two connections looking like different peers to
Windows.

### The reverse direction (Omarchy -> Windows): the first attempt

**Solved since: Windows doesn't pull, it sends a `ClipboardAsk` and waits
for a push, see that section below.** This is the investigation from before
that was known, kept for what it ruled out. The code no longer sends the
`HideMouse` described here, only the beat and the `MachineSwitched`
(`announce_big`).

The first live test confirmed real MWB's file auto-pull is gated on
receiving a `MachineSwitched` package (Type=77), not the `Clipboard` beat
alone (`Receiver.cs`'s `MachineSwitched` case calls `Clipboard
.GetRemoteClipboard`, guarded by `package.Des == Common.MachineID` and
`Clipboard.clipboardCopiedTime` being fresh) — so this repo implements
sending a beat, then a follow-up `MachineSwitched` addressed directly to
Windows' own machine ID (learned from its own traffic, persisted across
reconnects). This still didn't work, and the investigation that followed
is worth recording in full since a lot of otherwise-reasonable hypotheses
got ruled out one at a time:

- **Confirmed `clipboardCopiedTime` really is receiver-side**, set
  unconditionally by `Receiver.cs`'s `Clipboard` case
  (`Clipboard.clipboardCopiedTime = Common.GetTick();`) whenever a beat is
  received — not a sender-local variable as first suspected. The
  mechanism should work in principle.
- **Found and fixed a real, concrete bug along the way**: Windows' receive
  dispatcher (`Receiver.PreProcess`) keeps a 50-slot ring buffer of
  recently-seen package `Id` values, persisting for the *life of the
  Windows process* — any repeat is silently dropped (no log, no error,
  the `switch` statement never runs for it) — and `Clipboard`/
  `MachineSwitched` are **not** among the four types exempted from this
  (`ClipboardText`/`ClipboardImage`/`Handshake`/`HandshakeAck` are). This
  repo's `Id` counter started at a fixed value per connection, so every
  attempt after the very first silently resent an `Id` Windows already
  had cached — permanently deduped, since nothing else ever evicted those
  two slots. Fixed with a fresh random `Id` per send.
- **Captured a real `MachineSwitched` package live** from Windows' own
  `Ctrl+Alt+F1`-style switch (this repo already logs unhandled/rare
  package types when debugging) and confirmed it's preceded by a
  `HideMouse` (Type=50) package, not a `Clipboard` beat — and that its
  byte layout (Type/Id/Src/Des offsets, zero-filled Machine1-4 trailer) is
  **byte-for-byte identical** to what this repo already constructs.
  Replicated the exact real sequence (`HideMouse` then `MachineSwitched`,
  both addressed to the peer) instead of the beat-based approximation.
- **None of the above changed the observed result.** Confirmed correct
  packet bytes, the ID-dedup fix, and the real captured sequence — Windows
  still never connects to this repo's file-server listener (port 15100)
  to pull anything, tested repeatedly with fresh content each time.

**Root cause not found at the time.** The most likely explanation then was some
form of connection-identity bookkeeping this repo's two-connection
topology doesn't satisfy the same way a real MWB-to-MWB pair would (e.g.
`SocketStuff.TcpSockets`-style per-machine socket tracking, mentioned
elsewhere in this doc for the file-transfer handshake's `IsConnectedTo`
check, possibly mattering again here in a way not visible from the
isolated `MachineSwitched` case-block alone) — but this wasn't confirmed,
just the most plausible remaining candidate after ruling out everything
that was checked. It was close: Windows does check that socket
(`IsConnectedByAClientSocketTo`), and asks for a push when it isn't there.

### Awake (Type=21)

Sent to `ID.ALL` about once a minute (`frmScreen`'s timer,
`Common.SendAwakeBeat`) while the sending PC's "Block screen saver on other
machines" setting (`BlockScreenSaver`) is on, its desktop is the active one
(not the logon or screen saver desktop), and someone has used its real
keyboard or mouse since the last one; otherwise a plain `Heartbeat` goes.
A receiving MWB machine adds the sender to its pool and, if nothing local
happened since and its desktop is the active one, jiggles its own mouse a
few pixels and back, up to ten times (`HumanBeingDetected`, `PokeMyself`).
The Mac answers it with `IOPMAssertionDeclareUserActivity` (display awake,
idle timer reset, no movement) on a thread of its own, unless the screen
is locked (`CGSSessionScreenIsLocked`); Linux holds a systemd idle
inhibitor for 90 seconds (hypridle honors those), unless hyprlock is
running. Neither moves the pointer: a jiggle would fight relative mode's
tracked cursor and a drag held across a switch.

### ClipboardAsk: how files and big images get to Windows

Found 2026-11-23 by reading the PowerToys source again (`main`, after
v0.102): real MWB's pull, `Clipboard.ConnectAndGetData`, first checks
`Common.IsConnectedByAClientSocketTo(remoteMachine)`, i.e. whether
*Windows itself* opened a message connection to us. When this was found it
never had (the Linux build's reverse listener never logged an accepted
connection; on the Mac it does since, but files and images still go by the
ask), so instead of connecting to our port 15100 it sends us a
**`ClipboardAsk` (Type=78)**, a 64-byte package with `Des` = us,
`PostAction` (`uint`, offset 16: 0 Other, 1 Desktop, 2 Mspaint) and its
own name at 32..64. The asked machine is expected to connect to the
asker's port 15100 itself and **push**: clipboard handshake with
Type=`ClipboardPush` and the ask's `PostAction` echoed, then the usual
1024-byte header and body (`Receiver.cs`'s `ClipboardAsk` case). Both
builds used to drop Type=78 silently in the receive loop's catch-all, which
fits every observation above: correct beats and `MachineSwitched`, and
never a connection. **Confirmed live 2026-11-23:** a Finder file dragged to
Windows drew a `ClipboardAsk` with `PostAction` 1 (Desktop) about a second
after the drop, and the pushed file arrived. Both builds answer it
(`push_to_windows`, on `protocol/src/big_path.rs`): on the Mac Windows has
been seen fetching big images this way too, on Linux it's only tested
against a stand-in so far. The Windows receiver stops at
the header's size, needing the 1..=32 bytes of zero padding real MWB
always sends after the body (`push_padding_len`) or the socket closing
(v0.102; v0.103+ needs the end marker instead).

### File drag-and-drop (macOS build)

Ported from `DragDrop.cs`. All drag packages are plain 32-byte ones:
`ClipboardDragDrop` (70, "a machine has a dragged file", `Des=ALL`),
`ClipboardDragDropEnd` (71, "the drag went back"), `ExplorerDragDrop` (72,
"is a file being dragged on your screen?") and
`ClipboardDragDropOperation` (75, "you're the drop target").

**Windows -> Mac.** Windows' own hook sees the left button go down on a
file, and when the cursor crosses to us it finds the file via its helper
window, then sends 70 (broadcast) and 75 (`Des` = us). The Mac pulls the
file when the forwarded `WM_LBUTTONUP` arrives while that 75 is live
(real MWB's `DragDropStep10`, `GetRemoteClipboard("desktop")`): the usual
pull over Windows' port 15100, which serves `LastDragDropFile`. 71, or a
right click, cancels. The pure state machine is `protocol/src/drag_drop.rs`.

To let the file drop into any app instead, the Mac fetches it as soon as 75
arrives rather than on release, and starts a real macOS drag of it the way
real MWB catches drags on Windows: a tiny invisible panel under the cursor
takes one synthetic left press and turns it into an `NSDraggingSession`
(`macos/src/drag_source.rs`), then forwarded moves post as drags and the
forwarded release drops it (after waiting for the download, if needed).
Fetching early has a side effect on Windows: accepting the clipboard
connection resets its own drag state (`SendOrReceiveClipboardData` sets
`IsDragging = false`, `DragMachine = 1`). So if the cursor goes back to
Windows with the button still held, Windows doesn't send 71. In theory it
sends 72 as if a new drag were starting on the Mac (so while a drop is over
us, 72 counts as the drag leaving, not a question to answer), but live
2026-11-23 it sent neither: Windows' own `MouseDown` is apparently already
cleared by the helper's injected release. The only sign was the `HideMouse`
(50) every switch away from a machine sends it, and without handling it the
Mac's drag hung at the screen edge until the next click dropped it wherever
the cursor was. `HideMouse` addressed to us now cancels a drop too.

**Mac -> Windows.** Windows tracks the left button for every machine, so
when the cursor crosses back with it held (`Event.PrepareToSwitchToMachine`
-> `DragDropStep02`) it sends us 72 with `Src` = where the cursor went. A
Mac app writes what it drags to the shared drag pasteboard
(`NSPasteboardNameDrag`) when the drag starts, so "a file drag is in
progress" is: the left button is still held, and that pasteboard's
`changeCount` moved since the button went down (its contents outlive the
drag). If so, the Mac sends 70 and 75 (`Des` = 72's `Src`), keeps the file
as pending big-path content, and cancels the local drag with Escape before
releasing the button, so nothing gets dropped at the screen edge (real MWB
does that job by releasing over its helper window). On the drop Windows
runs `GetRemoteClipboard("desktop")`, which comes to us as the
`ClipboardAsk` above with `PostAction` Desktop.

Several files dragged from the Mac are pushed one per connection, all in
answer to that one ask: Windows' receiver accepts any `ClipboardPush`
connection, not just one it asked for. They must go strictly one after
another, since Windows handles one transfer at a time and refuses one that
waits more than 3s for the last (`ExecuteClipboardReceive`). Windows also
keeps reading past a file's size until the sender closes its side, then
saves the file and closes its own: so each push half-closes (`shutdown`
write) after the body and waits for that close before the next.

### The Windows companion app (multi-file drags, drops into any app)

PowerToys' drag-and-drop can't do more: its helper only reports
single-file drags (`DragDrop.cs`: "check if dragging a single file"), and
the receiving side always saves to `Desktop\MouseWithoutBorders\`. So
`windows/companion/` takes it over on Windows, with PowerToys' "Transfer
file" off (in the settings UI: "Transfer copied files to the remote
machine's clipboard", under "Share clipboard"). That setting gates
`DragDrop.cs` (`DragDropStep01` returns early) and also sending a file
copied on Windows (`Clipboard.CheckClipboardEx`'s `isFilePath` branch), but
not receiving one, so with it off files copied on Windows no longer reach
the other machine's clipboard. With it off,
PowerToys sends none of the drag packages above, not even 72, so the
bridge drives everything from two packages every switch sends anyway:
`MachineSwitched` (77) to the machine that gets control and `HideMouse`
(50) to the one that loses it.

**Link** (`protocol/src/companion.rs`, mirrored in
`windows/companion/Protocol.cs`): the bridge connects to the companion on
TCP 15102 on the PC its MWB connection goes to, with MWB's own v0.102
encryption and the same key. Frames are a 16-byte header (type u32,
reserved u32, length u64, little-endian) plus the payload zero-padded to 16
bytes. The first frame is `HELLO` (JSON `{"role", "name", "op"?, "id"?,
"version"}`); `version` is `PROTOCOL_VERSION` (4; missing before it
existed) and the companion logs a mismatch. It closes a connection that sends no
`HELLO` within 10s, keeps the control connection alive with TCP keepalive
(15s, 5s, 3 probes) and gives up on a data connection that stalls for 30s.
There's one control connection, a new one replaces the last. A bridge that
only copies files (Linux) connects with the role `copies` instead, any
number of them next to the control one: it carries `CLIPBOARD_TO_WINDOWS`
(8), `CLIPBOARD_TO_MAC` (6) and `CANCEL`, nothing about drags. A companion
from before that role hangs up on it. Files copied on Windows are offered
to every connected bridge, and a cancel concerns only the bridge it came
from or goes to. The one long-lived control connection carries `ACTIVE` (2), `INACTIVE` (3,
`{"drag_over", "button_held", "let_go"}`), `OFFER_TO_WINDOWS` (4) from the bridge,
`OFFER_TO_MAC` (5) from the companion, and `CANCEL` (7, `{"id"}`) either
way. Since version 4 `CANCEL` stops that offer's transfer: the side that
cancels sends it, then closes its end of the data connection, so the
other side takes the closed connection for a cancel, not a failure, and
closes its end too; a drag of it ends without a drop, and a copy of it
never reaches the clipboard. Both sides remember the last 64 cancelled
ids and refuse a data connection for one of them, in case the cancel
beats the connection. An older peer ignores `CANCEL` and only sees its
connection close. Both sides count each chunk's bytes against the offer's
sizes for the progress they show. An offer is `{"id", "files":
[{"name", "size"}]}`. Since version 3 a name can be a relative path
(`photos/2026/a.jpg`, always `/`): a dragged or copied folder is offered as
every file in it, named by its path from the folder down (a `\` in a
name is sent as `_`, since receivers also read it as a separator). Links to
folders inside a dragged folder aren't followed (the dragged folder itself
is, if it's a link); links to files are. Empty folders carry nothing, so a
dragged empty folder sends nothing at all. An offer stops at 50,000 files,
everything after that (the rest of the folder, later folders and files)
left out and logged. Walking happens off the UI and input threads; a drag
whose catch ended meanwhile, or a copy something newer replaced, isn't
offered once the walk is done, and a slow copy that arrives after
something newer was copied (on either machine) isn't put on the clipboard,
on the Mac or on Windows. A file that
vanishes before it's sent goes empty, keeping the others at their indexes,
and one that changed size since it was offered goes as it is then (never
more than its header says), the receiver logging the difference rather
than failing the rest. On the Mac, a copy the companion can't take after
all (the link drops while its folders are walked) goes the PowerToys way
if PowerToys can send it (a file up to 100MB, not a folder), and is logged
as not sent otherwise; of two that fail together, the newer is kept. Offer
ids are milliseconds since 1970, made unique even when two offers start in
the same millisecond. The
receiver rebuilds the folders under its own drop folder, each path part
made safe (`.`/`..` dropped; on Windows, device names like `CON` get a `_`
in front), every offered folder in one place, and any name that would land
on something already there, a file where a folder goes or a name the disk
sees as the same (other case on APFS and NTFS, a trailing dot on Windows),
gets " (2)". Only the top-level items go to the drop or the clipboard.
An older receiver loses the folders: an old companion turns the slashes
into `_` (`photos_2026_a.jpg`), an old Mac bridge keeps only the last part
(`a.jpg`, with same-named files numbered). File bytes go over a short data connection per drag
(`op` "get" when the companion sends, "put" when the bridge does): per file
`FILE_HEADER` (10, `{"index", "name", "size"}`), `FILE_CHUNK`s (11, up to
1MB) and `FILE_END` (12), then `DONE` (13). The bridge opens every
connection, so Windows needs one inbound firewall rule.

**Windows -> Mac.** MWB doesn't filter simulated input: anything the
companion injects while another machine has control is forwarded there,
and the real release happens on the other machine. So the companion never
injects while the Mac has control. When the Mac gets 77 it sends `ACTIVE`,
and the companion watches for a drag that crossed over. (It can't tell
from Windows' button state: live, `GetAsyncKeyState(VK_LBUTTON)` reported
the button up while a drag was crossing, though the drag's own key state,
handed to the catcher on `DragEnter`, had it down. So it puts the catcher up
on every switch and stands down after 1.5s if no drag arrives.) MWB
parks the Windows cursor (`Common.HideMouseCursor`: the primary screen's
centre, or y=4 with HideMouse on), the companion moves it back (see
**The parked cursor** below), and the Windows drag keeps hovering there. The companion covers the whole desktop with a nearly transparent
topmost window (fully transparent ones let drags fall through), re-raised
every 100ms to stay above MWB's own small window at the cursor; OLE's
periodic `DragOver` makes the drag enter it, which hands over every file
(`CF_HDROP`). It offers them to the Mac once per catch (the drag can
leave and re-enter the window), and the Mac fetches them and starts its own
drag of all of them. A release on the Mac before the files have all
arrived is held back (mouse moves swallowed, so the drop lands where it
was let go) only if they'll be in within a second, going by the
transfer's pace so far, and for a second at most; otherwise the Mac's drag
is cancelled at once and the files go to `~/Desktop/MouseWithoutBorders/`
when they arrive (holding up to 3s froze the cursor through most of a
500 MB transfer, live-found 2026-11-24). When control comes back to Windows the Mac sends
`INACTIVE` with `drag_over`: whether that drag is still over the Mac, not
let go, and `let_go`, whether the left button was released on the Mac
since control came there (plus `button_held`, all a version-1 companion
reads; the companion goes by whichever the bridge's `HELLO` version means,
so either side can be updated first). The drag's press happened on
Windows, so the release (MWB forwards it as `WM_LBUTTONUP`) is the only
part the Mac sees; neither its own button state nor whether a drop of the
offer started there says whether the user let go (a quick bounce can beat
the offer, and a drag of a folder or text has no offer). So the drag came
back unless `drag_over` is false and `let_go` is true. `let_go` is kept
across reconnects (Windows may still think the Mac has control), and a lost
connection sets it, since the Mac cancels its drag then. An offer that
arrives after a release on the Mac starts no drag, so `drag_over` can't
turn true after the user let go: its files are saved to the drop folder,
even if control has left the Mac by then. The Mac ignores any other offer
that arrives after control has left it (the drag came back before its
offer, and the companion hands it back on Windows). If the drag came back
(still held) the companion just steps aside and the Windows drag carries
on. A drag that never reached the catcher is left alone (known gap: one
let go on the Mac within the moment OLE takes to enter the catcher, about
100ms after crossing, then carries on on Windows). Otherwise it was let go
over a caught drag (dropped on the Mac), and Windows still thinks it's
held, so the companion releases it over its window,
ending that leftover drag harmlessly, right away while Windows surely has
control (an injected release would otherwise go to the other machine), and
ends the catch so a quick return to the Mac starts a new one. If the
bridge disconnects mid-catch instead, it injects nothing yet (with no
`INACTIVE`, the Mac may still have control and would get the release) and
keeps the catcher up, which is harmless while the cursor is parked. Once
the parked cursor moves, Windows has control again and it ends the
leftover drag, giving a bridge that reconnected meanwhile half a second to
settle it with its own `INACTIVE` first. (Not live-tested; it assumes MWB
keeps the parked cursor still while another machine has control.) `drag_over` deliberately isn't the Mac's button
state, which version 1 sent: the button can be held for something else by
then (a drag that started on the Mac), and a quick bounce can come back
before the Mac's drag has started. A replaced control connection (the Mac
reconnected) doesn't reset anything when it ends, since the new one is
live.

**The parked cursor.** The companion also puts the cursor back where it
left Windows (`ParkedCursor.cs`). MWB's mouse hook sends how far each move
is from the cursor's last known position (`Common.LastPos`) and swallows
the move, so moving the cursor from outside would go to the other machine
as one huge move. But after each package it sends, it re-reads the cursor
into `LastPos` (`Event.MouseEvent`, "Mouse cursor has moved unexpectedly").
So the companion calls `SetCursorPos` inside a low-level mouse hook of its
own, just before passing a real move on: a newer hook runs first, the move
it passes on was still measured from the parked position, and `LastPos`
then picks up the new one. Deltas stay exact even with the cursor right on
an edge, since the hook gets positions past it. A move Windows was already
handling is still measured from the parked position, though, which MWB
would send as a jump across the screen (live-found 2026-12-29: it pushed
the Mac's cursor off the edge and back to Windows about half the time). So
the hook drops those, and goes once five moves in a row were measured from
the new position. With a real mouse the cursor can also still be drawn at
the parked position while Windows says it's at the new one, so 200ms later
it's moved a pixel and back, outside the hook (whether that has it drawn
again isn't live-tested yet). It waits 400ms before moving the cursor, because MWB may
click at the parked position after a switch, to take the focus. Until then
the catcher hides the cursor.

Where it left comes from the Mac: the first `Mouse` package after a switch
over an edge is absolute (also in relative mode) and at the facing edge,
the same share of the way along it as on Windows' whole desktop
(`MachineStuff.MoveLeft` and friends). The Mac sends it as `LEFT_AT` (9,
`{"edge", "along"}`, version 5): the edge of Windows' desktop, and 0 to 1
along it from the top or left. It sends none after a hotkey switch (that
package is mid-screen) or when the cursor came in over a `neighbors` edge,
and the cursor stays parked then. Windows' own mouse history
(`GetMouseMovePointsEx`) can't tell: with a real mouse it holds the
swallowed moves too, and usually not the parked position, which it has to
be asked by (live-found 2026-12-29). (The hook was tested 2026-12-29 on a
real PC against a copy of MWB's hook logic, not yet with MWB itself.)

**Mac -> Windows.** On `HideMouse` with the left button held and a file
drag on the drag pasteboard, the Mac sends `INACTIVE`, cancels its drag
(Escape), sends `OFFER_TO_WINDOWS` and the files. Windows never saw the
press, so if the user lets go before the offer is here, only raw input shows
it (`ReleaseWatch`, on from an `INACTIVE` with `button_held`; not
live-tested): the files are saved to the desktop then, since a press
injected after that would stick to the cursor. That often comes right as the companion
is ending Windows' leftover drag from an earlier Windows -> Mac drag; a
press injected before that drag has ended goes to it, not the source
window, and the new drag never starts (live-found 2026-11-24), so the
companion waits up to 500ms for it to end on the catcher, and hides the
catcher, before pressing. It never presses (or releases) while the Mac has
control again (an `ACTIVE` since the last `INACTIVE`; the Mac sends
`INACTIVE` before the offer, which waits for its files to be listed):
Mouse Without Borders would forward the press and release to the Mac,
where they look like a drop of whatever is being dragged there (live-found
2026-11-24, a quick bounce back to the Mac). The files are saved to the
desktop then, and a release still owed is injected at the next
`INACTIVE` (unless that says a drag came back, whose own release ends it),
or after a disconnect once the parked cursor moves. One drag from the Mac
at a time: an offer that comes while another is being started or is
running is saved to the desktop. (The whole-desktop source window and stopping a bounced
drag's transfer were live-tested 2026-11-24; the no-press-while-the-Mac-
has-control guard is type-checked only, as that race didn't recur.) Windows is in control by then, so
injecting is safe: the companion puts a nearly invisible window over the
whole desktop (a small one at the cursor missed: the cursor is often still
moving fast from the crossing, and the press lands wherever it is by the
time Windows handles it) and presses the left button on it (Windows didn't see the real press, made
while the Mac had control), and turns that into a real `DoDragDrop` of
placeholder files that fill in as the bytes arrive (same-named files in
one drag get Explorer-style " (2)" names). Its `QueryContinueDrag` holds
the drop (`Continue` though the button is up) until every file is
complete, for at most a second: the cursor moves on meanwhile and the drop
lands wherever it is, so after that the drag is cancelled and the files
are saved to `Desktop\MouseWithoutBorders\` once they arrive. OLE only asks
`QueryContinueDrag` again when a message arrives, so a 50ms timer runs
during the drag. The user's real release, which Windows does see now, ends
the drag. Only `Copy` is allowed, so Explorer copies rather
than moves out of the temp folder.

**File copy and paste** goes through the companion too while it's
connected, since "Transfer file" off stops PowerToys sending files copied
on Windows. The companion watches the Windows clipboard
(`AddClipboardFormatListener`) and offers a new file copy with
`CLIPBOARD_TO_MAC` (6); the bridge fetches the files over a "get" data
connection and puts them all on its clipboard. A Finder copy goes the other
way with `CLIPBOARD_TO_WINDOWS` (8) and a "put" connection, and the
companion puts the files on the Windows clipboard once they've all arrived.
Each side remembers what it last put on its own clipboard, so a received
copy isn't offered straight back.

## The real blocker was never the wire protocol — it was Windows-side state

Everything above (crypto/framing/handshake) was correct from early in the
investigation. Mouse/Keyboard packets still never arrived for a long time
after that, and the cause turned out to be entirely on the Windows/PowerToys
side, in state the classic UI is supposed to manage but doesn't reliably:

### The Matrix and the MachinePool are two different lists, and neither one gets updated by the UI in this version

- **`MachineMatrixString`** (the visual 4-slot "Computer Matrix" grid used
  for edge-crossing routing) and **`MachinePool`** (the list `SwitchToMachine`
  actually resolves a name against, used by the `Ctrl+Alt+F1`-style hotkeys)
  are separate settings, both stored in
  `%LOCALAPPDATA%\Microsoft\PowerToys\MouseWithoutBorders\settings.json`
  (this version does **not** use the registry, despite the original
  open-source app historically doing so).
- A successfully connected new machine gets a **toast** ("Connected to new
  machine X") but the source path for a not-yet-pooled machine
  (`SocketStuff.MainTCPRoutine`'s `else` branch when
  `MachinePool.TryFindMachineByName` fails) only shows that toast — it never
  actually calls anything that adds the machine to `MachinePool`. This looks
  like a genuine gap/bug in this version (0.98.1.0).
- The classic "Machine Setup" UI's "Apply" button (`ButtonOK_Click` in
  `frmMatrix.cs`) does read the checked-checkbox + typed name and calls
  `MachineStuff.MachineMatrix = st` (which does persist to
  `Setting.Values.MachineMatrixString` per its property setter — verified by
  reading the source), yet in practice this **never actually persisted**:
  confirmed by re-opening the dialog after Apply (entry reverted to empty),
  confirmed again via a fresh Mini Log dump (`Matrix:` line unchanged), and
  confirmed a third time via direct inspection of `settings.json` on disk
  after a full PowerToys restart. Multiple candidate slots were tried (the
  slot showing a live "Connected" badge, and genuinely blank slots) with the
  same result every time. The `MachinePool` has no UI path to edit it at
  all.
- **The toast lies.** `Switch2()` (the `Ctrl+Alt+Fn` hotkey handler in
  `InputHook.cs`) shows "Control has been switched to X" unconditionally
  whenever the matrix slot has a non-empty name in it — it does **not**
  check whether `SwitchToMachine` (which it calls) actually succeeded.
  `SwitchToMachine` silently no-ops if `MachinePool.ResolveID(name)` returns
  `ID.NONE`. This produced a second very convincing false-positive signal
  (successful-looking toast, zero actual effect — same shape as the earlier
  `Src=0` bug, just one layer up the stack) that cost significant time
  before being traced back to the missing `MachinePool` entry.
- **The actual working fix**: fully close PowerToys, hand-edit
  `settings.json` directly — set `MachineMatrixString` to include your
  machine's name in one slot (position encodes physical left/right layout
  for edge-crossing) and set `MachinePool` to
  `"<ExistingName>:<ExistingID>,<YourName>:<YourMachineId>,:,:"` (comma-
  separated `Name:ID` per slot, matching `MAX_MACHINE`=4) — then relaunch.
  Both changes now persist correctly across restarts once written this way;
  the bug is specifically in the UI's write path, not in settings
  persistence itself. `<YourMachineId>` must exactly match the fixed
  `Src`/machine-ID constant your daemon sends (decimal form of the same
  `u32`).
- One extra gotcha while debugging this: **copying a live Windows file/folder
  to a shared location can silently return a stale previous copy** if the
  copy mechanism doesn't force a real overwrite — burned significant time
  cross-referencing an old `settings.json` before catching this. Always
  check the file's own timestamp/mtime before trusting a "fresh" copy, or
  delete the destination first to force a real overwrite.

### DNS/IP resolution for edge-crossing routing

Once a machine is genuinely in the Matrix, Windows still needs to resolve
its **name** to an **IP** to route edge-crossing Mouse packets to it (this is
separate from the already-open inbound TCP connection it's receiving your
Handshake over). Options, in order of what was tried:

1. **MWB's own "IP Mappings" tab** (Settings → Mouse Without Borders →
   IP Mappings): add `<name> <ip>`. Works, but produced a "Cannot resolve
   IP Address of the remote machine" toast on every fresh connection anyway
   (see below) — a resolve-then-fallback race, not an actual failure.
2. **A static Windows hosts-file entry**
   (`C:\Windows\System32\drivers\etc\hosts`: `<ip>  <name>`) — this is the
   one that actually eliminated the toast, because it lets the *first*, raw
   `Dns.GetHostEntry` call succeed immediately instead of failing and only
   then falling back to MWB's own mapping. Confirmed as sufficient on its
   own; the IP Mapping entry was later removed entirely with no regression.

### The "connection timed out" toast, and the reverse-connection theory

After fixing DNS resolution, a *different* toast appeared once per fresh
connection: "connection to `<name>` timed out". The working theory was that
Windows expects a **symmetric pair of sockets** between two real MWB
installs — the peer also opens its own outbound connection back to you, the
same way `MainTCPRoutine` handles both client- and server-role sockets
identically. Since this bridge only ever implemented the outbound leg
(`TcpStream::connect` to Windows' port `15101`), a listener was added
(`run_server_listener` in `daemon.rs`, sharing the same `run_session` logic
via a `wl: Option<&mut WaylandInput>` parameter — `None` for the listener
side, since nothing it might receive needs forwarding anywhere) so Windows'
reverse connection would have somewhere to land.

**This turned out to not actually be the fix** — the listener has never once
logged an accepted connection, even after the timeout toast stopped
appearing (confirmed by grepping the daemon's own logs; real Mouse/Keyboard
traffic keeps flowing the whole time regardless). Removing the hosts-file
entry again afterward and restarting PowerToys *still* didn't bring the
toast back, meaning whatever actually causes it appears to be transient —
possibly tied to the very first time a given machine gets newly registered
in Windows' own state, not something that recurs on ordinary reconnects.
The listener is harmless to keep but shouldn't be assumed necessary.

On the Mac, Windows does connect back (its log has hundreds of accepted
connections, and a first-time pairing needed the listener, see
`LISTEN_PORT` in `daemon/macos/src/main.rs`). Nothing but the handshake and
housekeeping has been seen on that connection: input, clipboard and drags
all come over the one the bridge made.

### Keyboard layout translation is not as simple as "load the matching XKB layout"

Windows' low-level keyboard hook reports a VK code per keypress, and how
that VK maps to evdev/XKB differs by *kind* of key:

- **Letters A-Z and digits 0-9**: Windows assigns the VK by *printed-letter
  intent* via the currently active layout, not raw physical position. On a
  QWERTZ layout (this user's is Slovenian, `si`/no variant — matches
  `localectl`'s `X11 Layout`), the keys physically swapped versus QWERTY
  (Y and Z) get VK codes that already reflect the swap. Loading the matching
  XKB layout on the Linux side (`xkb::Keymap::new_from_names` in
  `wayland_input.rs` — parameterized by layout/variant, read from
  `config.json`'s `xkb_layout`/`xkb_variant`, not hardcoded; the Omarchy
  plugin fills these in from `hyprctl getoption input:kb_layout`) re-applies
  the *same* physical swap a second time,
  so naively mapping `VK_Y -> evdev KEY_Y` and `VK_Z -> evdev KEY_Z` (as if
  VK encoded raw physical position) cancels out wrong. **Fix: swap the
  target evdev codes for VK_Y/VK_Z specifically** (`vk_keycode.rs`) so the
  two layout-driven swaps (Windows' and XKB's) cancel out correctly instead.
- **OEM/punctuation keys (`VK_OEM_1` through `VK_OEM_8`)**: no such clean
  rule — confirmed by testing that Windows' Slovenian keyboard driver
  assigns `VK_OEM_2` (nominally the US "/ ?" key) to the physical key that
  the matching `si` XKB layout puts apostrophe on (evdev 12, not the US "/"
  slot at evdev 53). Windows layout DLLs can and do reassign OEM VK<->
  scancode per layout, unlike the base alphabet. **The only reliable way to
  map an OEM key found to behave unexpectedly is empirically**: log the raw
  `vk` value the daemon actually receives for that physical keypress, cross-
  reference against `xkbcli compile-keymap --layout <layout>`'s output for
  the evdev code that key's *label* should produce, and hardcode that
  mapping — don't trust the VK's US-centric name.

### AltGr (Level 3) characters need a separate modifier from Alt, not just a VK mapping

Some layouts put characters on a third "Level 3" shift level reached via
AltGr (Right Alt) instead of Shift — on this Slovenian layout, `<`/`>` live
there on the comma/period keys (confirmed by reading the actual compiled
XKB data: `/usr/share/X11/xkb/symbols/rs`'s `latlevel3` block, which `si`
includes). Two things had to be right before these worked, verified via
raw wire logging:

- **Windows reports AltGr as a synthetic `VK_LCONTROL` immediately
  around the real `VK_RMENU`** (both press and release) — a well-known
  Windows low-level-hook quirk, confirmed empirically: every AltGr press
  logs `vk=0xa2` (Ctrl) then `vk=0xa5` (Right Alt), in that order, on both
  edges. Forwarding that fake Ctrl as a real Ctrl-held signal is mostly
  harmless on its own, but combined with the next point it meant AltGr
  combos could never resolve correctly.
- **The compiled keymap binds Right Alt to Mod5 (the XKB "Level3Shift"
  real modifier), not Mod1 ("Alt")** — this is what `level3(ralt_switch)`
  (pulled in by `si` via `rs(latin)`) actually does to `<RALT>`. The
  daemon originally folded `VK_RMENU` into the same bit as `VK_LMENU`
  (`MOD_ALT`, bit 3), which never engages level 3 at all — AltGr presses
  landed wherever Shift-state happened to leave them (level 1 or 2), never
  level 3. **Fix** (`daemon.rs`): on `VK_RMENU`, clear the fake Ctrl bit
  Windows' companion event set and set a separate `MOD_LEVEL3` bit
  (`1 << 7`) instead — libxkbcommon's legacy 8-modifier ordering
  (Shift/Lock/Control/Mod1/Mod2/Mod3/Mod4/Mod5 = bits 0-7) makes this a
  fixed, reliable bit position for any keymap using `ralt_switch`, no need
  to query the compiled keymap for it.

If a different layout's AltGr level doesn't work even with this fix in
place, check that layout's own XKB data for what it actually binds Right
Alt to (`ralt_switch` is the near-universal xkeyboard-config default, but
not guaranteed) before assuming the bit position is wrong.

### NumLock: don't forward Windows' keypress, don't trust either side's state

Numpad digit/operator keys are dual-function purely based on whichever
*receiving* side currently has NumLock locked — Windows' own NumLock state
is never communicated over the wire at all (Mouse Without Borders' wire
protocol has no field for it; a Keyboard packet is just a raw VK+flags per
keystroke). Forwarding Windows' NumLock keypress as a literal key event
does toggle this machine's own NumLock lock-state (the compiled keymap's
NumLock key has a `LockMods` action that Hyprland's own `xkb_state`
processes automatically on any raw keypress, virtual or real) — but that
lock-state is now unsynchronized with Windows', discovered directly:
testing the NumLock key once flipped this machine's lock-state off,
silently turning every numpad digit into a navigation key (Home/End/
arrows/etc.) instead, with no error anywhere. **Fix** (`daemon.rs`): don't
forward the raw NumLock keypress at all, and instead force NumLock-locked
(`1 << 4`, XKB's conventional Mod2) via the virtual keyboard's
`modifiers()` call on every numpad key event — so the two sides' NumLock
state never needs to be tracked, toggled, or agree at all.

## Suspend/resume: reconnecting fast instead of waiting out `SOCKET_TIMEOUT`

A laptop suspend leaves the live TCP connection to Windows silently dead for
the whole sleep duration (no FIN/RST — the kernel just stops), and a read
timeout's clock only really starts ticking down again after resume, since it
doesn't fire while the machine itself is suspended. Confirmed live: a
46-minute suspend meant the daemon sat on the dead connection for another
~5.5 minutes *after* waking before `SOCKET_TIMEOUT` (300s) finally noticed
and reconnected on its own — a real "control doesn't work" window every time
the laptop sleeps.

Fixed with `run_resume_watcher` (`daemon.rs`): an unprivileged subscription
to logind's `PrepareForSleep` signal on the system bus via `dbus-monitor`
(the same mechanism Omarchy's own pre-suspend lock monitor,
`omarchy-system-sleep-monitor`, already uses — no root needed). The signal
fires twice, `true` right before suspending and `false` right after
resuming; only the resume edge matters (forcing a reconnect before suspend
would just reconnect into a connection about to die anyway). On resume, it
force-closes ("`shutdown(Shutdown::Both)`") a clone of the client
connection's live `TcpStream` (published into a shared `Arc<Mutex<Option
<TcpStream>>>` by `run_client`), which makes the blocked read in
`run_session` return an EOF error immediately — the main loop's existing
"log it, sleep 3s, reconnect" handling already deals with that correctly, no
new error handling needed. If the network itself isn't back up yet, the
retry's own `TcpStream::connect` just fails and the normal 3s retry loop
keeps going.

Best-effort: if `dbus-monitor` can't be spawned at all, this logs once and
returns — suspend/resume falls back to plain `SOCKET_TIMEOUT` behavior,
same as before this existed.

## One environment quirk worth knowing if the systemd unit ever needs debugging

`daemon.rs` runs as a systemd `--user` service (see `../README.md` for
install steps) with no `Environment=` lines, yet it can still reach the
Wayland compositor — `WAYLAND_DISPLAY`/`XDG_RUNTIME_DIR` are already
present in the systemd user manager's own environment on an Omarchy/UWSM
setup, so a plain child service inherits them for free.

## Reference: example field values from a working setup

- Hostname: `WINPC`
- Machine ID: `123456789`
- Security key: your own PowerToys Mouse Without Borders shared key — never commit this
- Message port: `15101` (not the default-assumed `15100`)
