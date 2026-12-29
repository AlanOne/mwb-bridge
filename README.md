# MWB Bridge

Lets a Windows PC running Microsoft PowerToys' **Mouse Without Borders**
drive machines MWB doesn't support: a **Mac** and an **Omarchy (Hyprland)
Linux** machine. Each bridge pretends to be an MWB machine, so the Windows
keyboard and mouse cross over to it (by the screen edge or MWB's switch
hotkeys), and the clipboard, files and the lock-both-machines double-tap
carry across. An optional Windows tray app, the **companion**
(`windows/companion/`), adds multi-file and folder drag-and-drop and copy,
of any size, with progress and cancel.

- **macOS**: a menu bar app, see **macOS** below.
- **Linux (Omarchy)**: an Omarchy bar-widget plugin, described next.

(This project started as an Omarchy plugin, `omarchy-plugin-mwb-bridge`;
the old GitHub URL still redirects here.)

## Linux (Omarchy)

An Omarchy bar-widget plugin, with its own bundled daemon, that lets a
Windows PC's physical keyboard/mouse (via Microsoft PowerToys' **Mouse
Without Borders**) control an Omarchy (Hyprland) machine directly — a
software-KVM setup, without going through any of the mainstream tools
(Synergy/Barrier/Input Leap/Deskflow), all of which currently fail on
Hyprland because `xdg-desktop-portal-hyprland` doesn't implement the
`RemoteDesktop` portal they all depend on.

**Status: working end-to-end.** Mouse (movement, left/right/middle clicks,
extra side buttons like a Logitech MX Master's back/forward, vertical and
horizontal scroll) and keyboard both forward, via either edge-crossing or
the `Ctrl+Alt+F1`-style hotkey switch, plain-text and image clipboard
content syncs both ways automatically, copying a file on Windows makes it
pasteable here too and the other way round (see **Files** below),
double-tapping Windows' own lock hotkey locks this machine too, and it runs
as an auto-starting, auto-reconnecting systemd user service. See **Known
bugs** below for current rough edges.

**Needs PowerToys v0.102 or newer.** v0.102 and v0.103 each changed how
connections are encrypted, and Windows PCs on different sides of either
change can't connect to each other. The bridges speak both the v0.102 and
the v0.103 version and pick the right one per connection, so several PCs
don't have to update on the same day. With a PowerToys older than v0.102
the connection opens but nothing decrypts. On v0.103, input from a real PC
is live-tested on the Mac (2026-12-22), files and big clipboard content
only against Microsoft's own stream class so far. The Linux build is
live-tested end to end with a real v0.103 PC (2026-12-23), v0.102 only
against a stand-in for Windows in a container. See `daemon/PROTOCOL.md` for the details.

## Known bugs

- **Keyboard layout issues.** VK→evdev translation (`daemon/protocol/src/
  vk_keycode.rs`, shared by both the Linux and macOS builds) has only been verified against a Slovenian (QWERTZ)
  layout, where it now covers letters, digits, common punctuation, the
  numpad, and AltGr/Level-3 characters (e.g. `<`/`>`). Other layouts are
  likely to hit wrong characters somewhere, especially punctuation/OEM
  keys — Windows can reassign those to different physical keys per layout
  in ways that aren't derivable from the VK code alone (see
  `daemon/PROTOCOL.md`'s keyboard-layout section for how to work out a fix
  for your own layout empirically).
## How it's put together

`daemon/` is a Cargo workspace with three crates:

- **`daemon/protocol/`** — the entire MWB wire protocol (crypto, framing,
  handshake, clipboard chunking, file-transfer framing) plus the shared
  Mouse/Keyboard *decoding* logic (`input_handling.rs`: WM_* flag handling,
  VK→evdev translation via `vk_keycode.rs`, repeat-key dedup, the
  lock-combo detector, scroll-unit conversion) and the JSON config/status
  format. Entirely OS-agnostic — used unchanged by both platform builds
  below. The file transfers and the reconnecting are in here too. See
  `daemon/PROTOCOL.md` for everything reverse-engineered about the wire
  protocol, and several Windows-side PowerToys state bugs (matrix/pool
  registration, handshake checksums, package-ID dedup) that turned out to
  matter far more than the protocol itself — these apply identically
  regardless of which platform build you're pairing.
- **`daemon/linux/`** — the Omarchy build: talks straight to Hyprland's own
  exposed wlroots protocols (`zwlr_virtual_pointer_v1` for the mouse,
  `zwp_virtual_keyboard_v1` for the keyboard) to actually move the cursor
  and type. Runs as a systemd `--user` service, supervised by the plugin
  below (`manifest.json`, `BarWidget.qml` at the repo root — the standard
  Omarchy plugin layout — a thin QML front-end for status/settings; it
  builds and installs the daemon for you the first time it loads, nothing
  to build or install by hand). They're split this way because plugins run
  unsandboxed inside the long-running Omarchy shell process — real
  protocol/crypto/Wayland-protocol code doesn't belong in there.
- **`daemon/macos/`** — the macOS build (see **macOS** below for status):
  injects input via Core Graphics `CGEventPost` instead, and is its own
  small menu-bar app rather than a plugin hosted by anything else.

## macOS

**Status: mouse + keyboard forwarding (including window dragging,
double-click-to-zoom and held-key auto-repeat), clipboard sync (plain text and
images, both directions, formatted text not live-tested yet), Windows -> Mac file
copy/paste, and lock-both-machines all working end-to-end, packaged as a
proper autostarting `.app`, all live-tested against a real Windows PC.**

**Performance** (type-checked and unit-tested only, not yet live-tested):
- **After a network stall**, queued mouse moves are skipped to the latest
  one instead of replayed one by one, so the cursor catches up at once
  (both builds share the check; absolute moves only, since relative ones
  all count).
- **Starting a drag from Windows** no longer blocks input while the Mac
  puts up its drag panel: the steps run from later input and the input
  loop's ticks, and the cursor just waits on the panel for the few
  milliseconds that takes.
- **Windows-style keys** look up the focused app at most every half
  second (and again after any click or app switch), instead of an
  Accessibility query on most modifier presses.
- **Clipboard content from Windows** is decoded and put on the clipboard
  on a thread of its own, so a big image doesn't hold up the mouse.
- **The clipboard watcher** only reads the clipboard when it has changed,
  instead of converting an image on the clipboard to pixels every half
  second. On Linux, `wl-paste --watch` replaces spawning up to three
  `wl-paste` processes every half second.
- **Big transfers** are streamed a megabyte at a time both ways, so a
  100MB file no longer takes 200MB of memory, and clipboard text and
  images go out in one write instead of one per 64-byte package.
- **The companion link** comes up right after the bridge (re)connects, not
  up to five seconds later, and a companion that connects while the cursor
  is already on the Mac is told so, so a drag started then isn't missed.
- **Reconnecting** starts after 250ms instead of 3s, backing off to 4s
  while attempts fail. Each connection also skips most of its key
  derivation (about 30ms each, see `daemon/PROTOCOL.md`), and files
  dragged from Windows through the companion are created before the
  connection opens, so the drag can start sooner.
- **Linux** sends each input event without waiting for the compositor to
  answer, and turns off Nagle on its connection to Windows.

**After sleep** the bridge reconnects as soon as the Mac wakes. A
connection that lived through a sleep is usually dead without either side
noticing, so a watchdog spots the wall clock jumping ahead and drops it,
and the normal reconnect runs straight away instead of after the 5-minute
read timeout. The companion connection is dropped and remade the same way,
and the connections to Windows (both directions) and to the companion use
TCP keepalive, so a PC that vanishes without a sleep is noticed within
about half a minute (keepalive not yet live-tested). If keepalive can't be
turned on, a connection with nothing at all received for 5 minutes is
still dropped, as before.

**Switching away releases held keys** (both builds, type-checked and
unit-tested only): when control leaves this machine, every key and
modifier Windows left held is released, as real MWB does. Before, a hotkey
switch such as Ctrl+Alt+F1 could leave Ctrl and Alt held here, turning
every later click and key into a shortcut. Mouse buttons stay held, as on
real MWB, since releasing one would drop a drag at the screen edge; on the
Mac a file drag that nothing on Windows takes over is cancelled instead.
When the connection drops with a button held, Escape cancels any drag
before the button is released. Both builds also ignore
everything but the handshake until Windows has answered the handshake
challenge (v0.103 proves the key while setting up the connection), so a replayed or redirected connection can't inject input, and
the Linux build no longer logs every key and mouse packet to the journal.

**The Mac stays reachable** (live-tested 2026-11-24):
while the bridge is connected and the Mac is on power, it holds macOS's
"no idle system sleep" assertion. The display still turns off after its
idle time, but the Mac stays awake behind it instead of going to sleep,
which it otherwise does soon after (and in clamshell mode, lid closed with
an external display, straight away). A sleeping Mac drops the connection,
so input from Windows can't wake it, only opening the lid can. Crossing
over to the Mac (by the edge or a hotkey) and using it wakes the display.
A reconnect doesn't let go of the hold: only after the bridge has been
disconnected for 45 seconds may the Mac sleep again. On battery it may
still sleep (a UPS counts as power), and closing the lid with no external
display always sleeps it.

**Screen stays on while you use Windows** (live-tested on the Mac
2026-11-24, Linux type-checked only): with "Block screen saver on other machines" on
in PowerToys' Mouse Without Borders settings, Windows tells every machine
about once a minute that someone is using it. The Mac then counts that as
user activity (its display stays on, nothing moves), and Linux holds a
systemd idle inhibitor for the next 90 seconds, which Hyprland's idle
daemon honors (nothing moves there either). A locked Mac or Linux session
is left alone, so its screen can still go dark.

**Wired over Wi-Fi**: when Windows answers on both an Ethernet cable and
Wi-Fi (mDNS returns an address per interface), the bridge tries the wired
addresses first (the one that worked last before the others), and a
connection that ended up on Wi-Fi moves to the cable once a wired path
appears. An address that doesn't answer holds up the next one for 0.3
seconds, and Wi-Fi for 1.5 (3 each before 2026-12-23). Live-found: the same PC answered in under
1 ms over the cable versus 50 ms on average (135 ms worst) over Wi-Fi,
where input arrived in bursts. See `daemon/macos/src/route.rs`.

**Mac -> Windows big transfers** used to be impossible: Windows never
connected back to fetch anything this bridge announced. The cause turned
out to be Windows asking the Mac to push instead (`ClipboardAsk`, see
`daemon/PROTOCOL.md`), which the bridge ignored. Now answered:
- **Copying a file in Finder** makes it pasteable on Windows (not yet
  live-tested): it's sent as soon as you copy, and Windows puts it on its
  clipboard. Without the companion, one file per copy (Windows' clipboard
  takes one received file per transfer, so a multi-file copy sends its
  first), 100MB max, no folders; with it (see **Windows companion app**
  below), any number of files and folders, of any size.
- **Images over 1MB arrive at full size** (seen live in the log: Windows
  fetched 1.8 and 3.0 MB screenshots; pasting one not yet checked): a downscaled copy that fits the small path goes at once
  (a busy 2560x1440 screenshot arrives around 1046x588), then the
  full-size PNG is offered over the big path, and Windows' clipboard gets
  it in place of the small one when Windows fetches it (`ClipboardAsk`).
  If Windows never fetches it, the downscaled copy stays, as before.

**Without the companion** (PowerToys' own file path), three fixes, all
live-tested on the Mac 2026-11-24 (Linux type-checked only):
- **File names starting with "image" or "text"** (`image001.png`, `Text
  notes.txt`) now arrive. Windows took any name starting that way for
  clipboard data and dropped the file, so the bridges now send the name
  behind a `/`, as real MWB sends a full path.
- **Text over 1MB copied on Windows** now arrives as text (live-tested
  with 2MB of random text, which still compresses to over 1MB). It used to
  be saved as a file called `text`.
- **A copy holding both text and an image** (spreadsheet cells, for
  example) now goes to Windows as the text, as real MWB does, instead of a
  picture of it. A copy holding an image and only its web address (how
  browsers copy an image) still goes as the image (live-tested from Chrome
  and Safari, pasted into Paint and Word).

**Windows -> Mac files** are saved to
`~/Library/Caches/mwb-mac-bridge/received-files/` and put on the clipboard
as a file, so pasting in Finder copies them out. Without the companion,
one file per copy, 100MB max, no folders — real MWB's own limits; the
companion (below) lifts all three. Each copy gets a folder of its own in
there (`copies/`), so a later file with the same name doesn't replace one
that's still on the clipboard, and folders older than a day are deleted
(not yet live-tested).

**What counts as a new copy** (both bridges, unit-tested only, not yet
live-tested):
- Copying again here what last came from Windows is sent now. It used to
  be taken for an echo of Windows' own copy, so Windows kept whatever it
  had copied since.
- A copy made while no PC is connected goes out at the next connect only
  if it's less than 30 seconds old (a short network drop). It used to go
  to the next PC that connected, however old it was.
- A file from Windows with accented letters in its name (`č`, `š`, `ž`) no
  longer goes straight back to Windows from the Mac.
- Something big that takes a while to arrive from Windows no longer lands
  over anything copied since, on either side.

**Dragging a file between machines** (live-tested both ways 2026-11-23): drag a file
in Explorer or Finder across the screen edge and let go on the other
machine, as with real MWB (PowerToys' "Transfer file" setting must be on).
100MB max per file and no folders, same as real MWB, unless the Windows
companion app (below) handles drags instead. From the Mac you can
drag several files at once (live-tested 2026-11-23: they all land in
one Explorer window); from Windows only one,
since PowerToys only reports single-file drags.
- **Windows -> Mac**: drops into whatever app you let go over (a Finder
  window, the Desktop, a chat app's attachment area...), live-tested
  2026-11-23, including going back to Windows mid-drag, which cancels it
  cleanly (and, through the companion, stops the files' transfer then
  rather than fetching the rest only to delete it; live-tested
  2026-11-24). As soon as the drag reaches the Mac the file starts
  downloading and a real macOS drag of it is started under the cursor (see
  `daemon/macos/src/drag_source.rs`). Letting go just before the files have
  arrived holds the drop (the cursor stays put) for up to a second; if
  they're still arriving then, or if they plainly won't be in within that
  second (going by how fast they're arriving), the drag is cancelled at
  once and they're saved to `~/Desktop/MouseWithoutBorders/` once they
  have, so a big transfer never freezes the mouse (live-tested 2026-11-24
  with 500 MB; it used to hold up to 3 seconds, which froze the cursor
  through most of such a transfer). A click, a key or switching machines meanwhile ends the wait
  straight away the same way, and so does a lost connection (not yet
  live-tested). If you let go before the drag could start, the file is
  saved to `~/Desktop/MouseWithoutBorders/` and shown in Finder instead
  (where real MWB saves drops on Windows).
- **Mac -> Windows**: when the cursor leaves the Mac mid-drag, the drag
  here is cancelled (so nothing is dropped at the screen edge) and the
  file is offered to Windows, which fetches it when you let go there and
  saves it to `Desktop\MouseWithoutBorders\`. This relies on answering
  Windows' `ClipboardAsk` (see `daemon/PROTOCOL.md`'s drag-and-drop
  section), confirmed live as what Windows sends, which likely also
  explains the big-path wall above.

**Windows companion app: several files, and dropping into any Windows
app.** Live-tested both ways 2026-11-23: four files dragged from Finder
into a Windows app, and 3 and then 12 files dragged from Explorer straight
into a Mac app. `windows/companion/` is a
small C# tray app for the Windows PC that takes over file drag-and-drop
from PowerToys, which can only hand over one file per drag and always
saves a drop to `Desktop\MouseWithoutBorders\`. With it:
- **Windows -> Mac** carries every file of a drag, and drops them into
  whatever Mac app you let go over.
- **Mac -> Windows** starts a real Windows drag of the files under the
  cursor, so they drop into whichever Explorer window or app you let go
  over. Letting go before they've fully arrived holds the drop for up to a
  second; if they're still arriving then, or the drag can't start, they're
  saved to `Desktop\MouseWithoutBorders\` as before (the one-second limit
  live-tested 2026-11-24 with 500 MB files).
- **File copy and paste** goes through it too, both ways (live-tested
  2026-11-23: 7 files from Finder to Explorer, 2 from Explorer to Finder):
  files copied in Explorer land on the Mac's clipboard, and
  files copied in Finder on Windows' clipboard, all of them, as soon as
  they've arrived. PowerToys only sends one file per copy, up to 100MB.
- **The Windows cursor stays where it left** while the Mac has control.
  PowerToys parks it at the top middle of the primary screen (or the center
  of it, with "Hide mouse at the screen's edge" off) and has no setting to
  leave it alone. The companion puts it back at the edge it crossed, about
  half a second after the switch and once the mouse moves (tested on a real
  PC against a stand-in for PowerToys' mouse hook 2026-12-29, not yet
  live-tested with PowerToys itself). It stays parked after a hotkey
  switch, and while a Linux machine has control.
- No size limit per file.
- **Folders of many small files** are written without flushing each file
  to disk, on both sides: 1,000 files of 8 KB took 4.8 seconds to save on
  the Mac and now take 0.1 (measured on one machine 2026-12-23, not yet
  live-tested between two). A big offer (up to 50,000 files) no longer
  runs into the time the PC allows for laying it out, or into the size
  limit of the message that lists it.
- **Folders** go through it too, both ways, dragged or copied (live-tested
  2026-11-24): each folder arrives whole,
  with its subfolders, and the drop or paste hands on the folder itself.
  Empty folders aren't carried (a dragged empty folder sends nothing), and
  one drag or copy carries at most 50,000 files. Without the companion, folders
  still aren't supported (zip them), as with PowerToys itself.
- **Progress and cancel** (live-tested both ways 2026-11-24 with 500 MB): a transfer that takes more than a second shows its
  progress on both machines, in the Mac's menu bar (the percentage next
  to the icon, and a line such as "Sending to Windows: 120 MB of 260 MB
  (46%)" in its menu) and in the companion's tray: its icon turns into the
  percentage with a bar under it (live-tested 2026-11-24), and its menu and
  tooltip say the same as the Mac's. Both
  menus then have "Cancel Transfer", which stops it on both sides: a drag
  of it ends without a drop, a copy never reaches the clipboard, and the
  part that arrived is deleted (on the PC only since 2026-12-23, also
  when the connection drops; not yet live-tested).

Setup:
1. Untick "Transfer copied files to the remote machine's clipboard" under
   "Share clipboard" in PowerToys' Mouse Without Borders settings (the
   setting called `TransferFile`). It also switches PowerToys' own
   drag-and-drop on, which catches the same drags as the companion, and the
   two fight (the companion shows a warning while it's on). It also stops
   PowerToys sending files copied on Windows, which the companion does
   instead.
2. Install it, either on the PC itself with
   `powershell -ExecutionPolicy Bypass -File windows\companion\install.ps1`
   from a checkout of this repo (add `-InstallSdk` to install the .NET 8 SDK
   for the current user first), or from the Mac with
   `windows/companion/install.sh <ssh-host>` (needs SSH access to the PC,
   PowerShell as the SSH shell, and the .NET 8 SDK on the Mac, `~/.dotnet`
   works). Either builds the app (with the .NET runtime bundled in when
   the PC lacks a machine-wide .NET 8 desktop runtime), copies it to
   `%LOCALAPPDATA%\MwbBridgeCompanion\app\`, opens TCP port 15102 to the
   local network in the firewall and registers a "MWB Bridge Companion"
   logon task that starts it (and starts it now). It also removes any
   firewall rules that block the app, which Windows adds when its "allow
   access" prompt is dismissed. Without admin rights it uses a
   Startup-folder shortcut instead, the firewall rule is left to Windows'
   own prompt, and block rules are only reported: re-run it from an admin
   PowerShell to clear them. The security key is read from PowerToys' Mouse
   Without Borders settings, so there's nothing to configure;
   `%APPDATA%\MwbBridgeCompanion\config.json` can override it
   (`{"security_key": "...", "port": 15102}`). Re-run either to update,
   and update the companion whenever you update the bridge: they speak a
   versioned protocol. Either side still works with the other's previous
   version, and the companion's log says when the two differ.
3. The Mac bridge finds the companion by itself on the PC it's connected
   to. Without one it uses PowerToys' own drag-and-drop, as above. When
   the bridge connects, the companion also checks that it's in both of
   Mouse Without Borders' lists (`MachineMatrixString` and `MachinePool`,
   see "On the Windows side" below), read the way PowerToys reads them,
   and shows a warning once if it isn't: missing, a layout slot with
   spaces around the name, a pool PowerToys would throw away (one slot
   that isn't `name:id`), or an ID that a later slot takes away, or that
   is 0 or 255 (live-tested 2026-11-24).

The log is `%LOCALAPPDATA%\MwbBridgeCompanion\companion.log` (also under
the tray icon's menu: the same two-headed arrow as the Mac's menu bar
icon, black or white to suit the taskbar). How it works, and the protocol between the two, is
in `daemon/PROTOCOL.md`'s companion section.

**Formatted text**: text keeps its formatting both ways. What's copied goes
over as plain text with, if the app offered them, HTML and RTF next to it, as
between two Windows PCs, and the app you paste in takes the one it likes
best (its "Paste and Match Style" gives the plain text). Formatting that
would take more than about 256 KB is left out, so a big copy can't hold up
the mouse. Some Windows copies (seen from a browser) arrive as HTML only, and
get a plain-text version made from it. Unit-tested, and against a macOS
pasteboard of its own, but not yet live-tested against a real PC, except
that HTML-only copies were with an earlier version.

**Locking this machine** (in response to Windows' own lock-both-machines
double-tap) works differently here than on Linux — macOS 26 removed the
classic `CGSession -suspend` trick entirely, and there's no direct public
API for this. Implemented instead by synthesizing the system-wide
`Cmd+Ctrl+Q` "Lock Screen" shortcut via `CGEventPost` — but **posted at
`CGEventTapLocation::Session`, not `HID`** (confirmed live: `HID`, what
every other event in this codebase uses, silently doesn't trigger this
particular global shortcut; `Session` does). See `cg_input.rs`'s
`lock_screen` for the full story, including two other approaches ruled out
live first.

**Note on clipboard content types**: copying an image *file* (Explorer/
Finder "Copy" on a `.png` on disk) is a different clipboard content type
(a file reference) from "copy image" (a screenshot tool, or Preview/an
app's Edit > Copy) — the former goes through file copy (Windows -> Mac
only), the latter through clipboard image sync. On the Mac, Cmd+Shift+3
saves a screenshot to a file; **Cmd+Ctrl+Shift+3** is the one that copies
it to the clipboard (Win+Ctrl+Shift+3 on the Windows keyboard).

Menu bar icon is a simple procedurally-drawn double-headed arrow
(`macos/src/tray.rs`'s `bridge_icon`), rendered as a template image so it
adapts to light/dark menu bar appearance — not a real designed asset, but
no longer the plain placeholder square either. The app is menu-bar-only
(no Dock icon/app-switcher entry) via `Info.plist`'s `LSUIElement=true`
**plus** `tao`'s `EventLoopExtMacOS::set_activation_policy(Accessory)` —
confirmed live that `LSUIElement` alone isn't enough, since tao's own
`NSApplication` setup defaults to the Regular policy regardless.

**Fixed: Accessibility grant now survives rebuilds.** Originally signed
ad-hoc (`codesign --sign -`), which derives its "identity" from the
binary's own hash — confirmed live that this broke mouse/keyboard
forwarding silently (no error) after every single rebuild, and even
toggling the existing Accessibility entry off/on didn't fix it, only fully
removing and re-adding it did. Fixed by generating a stable local
self-signed code-signing certificate (`install.sh` does this automatically
on first run — `security find-certificate`/`openssl req`/`security
import`, entirely scripted, no Keychain Access GUI needed) and signing
with that instead. Confirmed live, 2026-09-22: rebuilt with a real source
change, Accessibility kept working with zero manual steps. Two one-time
exceptions (both already behind you after the first install with this
identity): switching an existing ad-hoc install over needs one manual
re-grant, and the very first time `codesign` uses the new certificate's
private key, macOS may show a one-time keychain password prompt — if it
keeps prompting on every rebuild rather than just once, also run (once,
needs your login password, deliberately not scripted):
```sh
security set-key-partition-list -S apple-tool:,apple:,codesign: -s ~/Library/Keychains/login.keychain-db
```

**Fixed: window dragging and double-click-to-zoom.** `cg_input.rs` always
posted plain `MouseMoved` while a button was held (instead of the
`*MouseDragged` event types macOS's live window-drag-tracking specifically
watches for — a dragged window only snapped to its final position on
mouse-up rather than following the cursor), and never set
`EventField::MOUSE_EVENT_CLICK_STATE` (so no synthesized click was ever
recognized as a double-click, e.g. title-bar zoom silently did nothing).
Both fixed — `move_absolute` now tracks which button is held and posts the
matching Dragged type, and `button` tracks click timing/position to set a
real click count on both the down and up events.

Requires **Accessibility permission** (System Settings > Privacy &
Security > Accessibility) granted to the running binary — `CGEventPost`
silently does nothing without it, no error. Config lives at
`~/Library/Application Support/mwb-mac-bridge/config.json` (same fields as
the Linux build's `config.json`: `security_key`, `windows_ip`,
`machine_name`, `machine_id`, `scroll_speed`; `xkb_layout`/`xkb_variant`
are ignored here — the Mac's own selected input source handles character
mapping instead, same division of responsibility XKB has on Linux). A
template is written on first run if none exists. The menu bar icon's
"Settings..." window edits the main fields (Windows PC, security key, this
Mac's name and ID, scroll speed, and the two app lists of **Windows-style
keys** below), keeps everything else in the file as it
was, and restarts the app to apply them; "Edit Config..." opens the file
for the rest, then "Restart App". It checks that the Windows PC has a port
(`windows-pc.local:15101`), and won't save over a config.json that doesn't
parse (fix that with "Edit Config..." first). The menu also shows the
connection's link (Wi-Fi, or the interface's name otherwise, with the
round-trip time TCP measures) and has "Reconnect Now" (the window,
pasting into it included, live-tested 2026-11-24; the link line and
"Reconnect Now" type-checked only). `self_register` and the other fields
not in the window are set with "Edit Config...", then "Restart App".

**Disconnect** in the menu stops Windows from sending the cursor to the
Mac, say while someone else is using the PC and might push the mouse over
by accident. If the cursor is on the Mac at that moment, it's handed back
to the middle of the PC's screen first. The Mac then drops its
connections, turns Windows' own away and doesn't reconnect until you
choose **Connect** in the same menu. A slash crosses out the menu bar icon
meanwhile. The choice survives restarts and logins (it's kept as a file
called `disconnected` next to config.json). **Quit** hands the cursor
back the same way, waits until every key and button held here has been let
go of (as "Restart App" does too), and now really quits: the LaunchAgent only restarts the
app after a crash or "Restart App", so it stays stopped until you open
"MWB Mac Bridge" again or log in. Live-tested 2026-11-24: starting
disconnected from that file, refusing Windows meanwhile, and reconnecting
once it's gone. The menu items, the hand-back and Quit are type-checked
only.

**More than one Windows PC** (say one at home and one at the office): list
the others in `other_windows_pcs`, each with its own PowerToys key. The Mac
connects to whichever it can reach, trying `windows_ip` first, and a dropped
connection retries the same PC before moving on. Add the Mac to each PC's
MWB layout under the same `machine_name` and id (steps below). The Linux
build does the same (tested in a container 2026-12-23, not yet with more
than one real PC).

```json
"other_windows_pcs": [
  { "windows_ip": "home-pc.local:15101", "security_key": "that PC's key" }
]
```

**Also requires the Windows PC to actually know about this machine** —
PowerToys' Settings UI has a known bug (see `daemon/PROTOCOL.md`) where
adding a new machine via the UI doesn't reliably persist to
`MachineMatrixString`/`MachinePool`/`Name2IP` in
`%LOCALAPPDATA%\Microsoft\PowerToys\MouseWithoutBorders\settings.json` —
if the handshake succeeds but Windows never sends anything further
afterward (not even periodic Hi pings), this is almost certainly why; quit
PowerToys fully, hand-edit those three fields to match the existing
entries' format, relaunch.

**Install (builds, packages as `~/Applications/MWB Mac Bridge.app`, and
registers a LaunchAgent so it starts at login and auto-restarts on
crash, but not after the menu's Quit — the counterpart to the Linux build's systemd `--user` service):**

```sh
bash daemon/macos/packaging/install.sh
```

Re-run it any time after pulling changes to rebuild and reinstall in place.
First run needs a one-time manual step (can't be scripted — it's a macOS
security gate): add `MWB Mac Bridge.app` in System Settings > Privacy &
Security > Accessibility. It won't necessarily be listed automatically
until it's actually tried to post an input event — use the **+** button
and browse to `~/Applications/MWB Mac Bridge.app` if it's missing. The
grant survives later rebuilds, thanks to the stable self-signed certificate
`install.sh` sets up (see **Fixed: Accessibility grant now survives
rebuilds** above).

**Keyboard layout (one-time, also manual).** Apple's own "Slovenian" layout
is a different layout from the Windows one (QWERTY, different punctuation and
Option characters), so with it the Windows keyboard types wrong characters.
`install.sh` installs **Slovenian (Windows)**, generated from Microsoft's own
Windows Slovenian definition (`daemon/macos/packaging/keylayout/`: `kbdcr.klc`
+ `gen_keylayout.py`, re-run the script after changing `keycode_macos.rs`).
Pick it in System Settings > Keyboard > Text Input > Edit > + (under
Slovenian or Others; log out and back in if it isn't listed), and remove
Apple's Slovenian. AltGr is Right Alt as on Windows; Left Alt types the same
characters, since a Mac layout can't tell the two Option keys apart.
Terminals that turn Option into Alt need that limited to the left key, or
AltGr can't type anything there: in Ghostty, `macos-option-as-alt = left`.

**Windows-style keys** (menu bar toggle, on by default): Ctrl and Win swap
so Ctrl+C/V/Z/... work as on Windows, except in terminals, where Ctrl stays a
real Ctrl and Ctrl+Shift+C/V copy/paste. Also Home/End and Ctrl+Home/End in
text fields, Ctrl+arrows/Backspace/Delete by word, Alt+Tab, Alt+F4, a lone
Win tap (not Win+click or Win+scroll) for Spotlight, Win+E for a Finder window, Win+Shift+S to snip to the
clipboard, Print Screen for the whole screen to the clipboard, and Finder's
Enter/Backspace/Delete/F2. Rules live in `daemon/macos/src/windows_keys.rs`.

Two lists in "Settings..." say which apps are different, by their names as
in Applications, with commas between (`terminal_apps` and
`windows_keys_off_apps` in config.json, lists of names there; type-checked
and unit-tested only). **More terminal apps** adds to the terminals the
bridge knows: Ghostty, Terminal, iTerm, WezTerm, Alacritty, kitty and Warp.
**Windows-style keys off in** is for apps that should get every key as it
is, such as a remote desktop (`Windows App`), a virtual machine or a game:
Ctrl stays Ctrl, Win is Command, and none of the shortcuts above work there.

**Clipboard sync** in the menu bar pauses the clipboard: while it's
unticked, nothing copied on the Mac goes to Windows, and nothing copied on
Windows goes to the Mac's clipboard. File copies still on their way are
stopped, and what was copied before or during the pause doesn't follow once
you tick it again, so copy it again then. (Windows may not send the very
same text or image a second time until control has switched machines.) Drags
still work. Windows itself still sends the Mac what's copied there, and the
bridge throws it away. The choice survives restarts (`clipboard_sync` in
config.json). Type-checked and unit-tested only.

**Notifications** tell you when something copied or dragged between the Mac
and Windows didn't get through, or was left out (without the companion:
folders, empty files, files over 100 MB, and all but the first file of a
copy). As every copy is offered to the other machine, a problem with one is
only shown once you've gone over there, not when you copy and paste on the
same machine. Cancelling a transfer yourself shows nothing. Trouble Windows
runs into after everything has arrived (a locked clipboard, say) isn't known
here, so that's only in the companion's log. macOS asks once whether "MWB Mac Bridge" may send notifications, which can be
changed in System Settings > Notifications. Type-checked and unit-tested
only.

**Media and extra keys** (live-tested on the Mac 2026-11-24, Linux
type-checked only): volume up/down, mute, play/pause and next/previous
track work as an Apple keyboard's do (holding a volume key keeps going),
F13-F20 (F13-F24 on Linux) arrive as themselves, and Print Screen, Scroll
Lock and Pause arrive as F13-F15, where an Apple extended keyboard has
them (Print Screen takes a screenshot instead with Windows-style keys on).
The menu key arrives as the Mac's contextual-menu key. Media Stop works on
Linux; the Mac has no counterpart for it.

For quick iteration without the full install (no autostart, no bundle):

```sh
cargo run -p mwb_mac_bridge
```

## Clipboard

Text and images both sync both ways automatically (text with its
formatting on the Mac, as plain text on Linux) — copy on Windows
and it's applied to this machine's clipboard (on Linux via `wl-copy`), copy here and
it's sent to Windows (detected with `wl-paste --watch`, or by polling
`wl-paste` every 500ms if that can't run; both need `wl-clipboard`
installed, which is standard on Omarchy). A screenshot or
"copy image" (no file involved) works the same way as text — a small image
sends inline, a larger one (screenshots routinely exceed the small-path
size limit) is announced and goes over the same kind of connection as a
file. Applying one side's copy to the other doesn't bounce straight back —
each side tracks what it just applied from its peer and skips re-sending an
exact echo of it.

## Files

This is about the Linux build, see **macOS** above for the Mac.

Copying a file on Windows makes it show up here as a real, pasteable
clipboard entry (a `text/uri-list` pointing at a copy of it in a folder of
its own under `~/.cache/omarchy-mwb-bridge-files/copies/`, deleted after a
day), live-tested including an actual paste into a file manager. A file
copied here goes to Windows' clipboard. That's PowerToys' own way, with its
limits: one file per copy (the first of several), 100MB at most, no
folders.

With the Windows companion app (see **macOS** above) running on the PC,
copied files go through it instead, both ways: any number of files and
folders, of any size. The Linux build connects to it by itself, and its
menu on the PC can cancel a transfer. It needs a companion installed on
2026-12-23 or later, with an older one files go PowerToys' way. A Mac and
a Linux machine can use the same companion at the same time. Dragging
files to or from Linux isn't supported.

Live-tested with a real PC: copying a file on Windows and pasting it here
(before the companion could do it), and the connection to the companion
(2026-12-23). Copies from here to Windows, big images included, and copies
through the companion either way have only been tested in a container
against a stand-in for the Windows side (2026-12-23).

## Relative mouse mode (games)

In PowerToys' default mode Windows sends absolute cursor positions, so mouse-look in a game on the
bridged machine stops as soon as the Windows-side cursor reaches the screen edge (it switches back).
Turn on **Move mouse relatively** in PowerToys' Mouse Without Borders settings and both bridges
handle it: Windows sends raw movement, and the bridge itself notices the cursor being pushed off the
edge that faces Windows and hands control back (a `NextMachine` package). That edge is learned from
where the cursor enters after a switch; set `"windows_side": "left"` (or right/top/bottom) in
config.json to fix it instead.

If an edge leads to another machine instead of Windows (e.g. a desk laid out laptop | Mac | PC),
map it in `neighbors` by that machine's MWB id (its number in Windows' `MachinePool`, e.g.
`alan-mac:3`): `"neighbors": { "right": 3 }`. Pushing off that edge asks Windows to switch straight
to that machine. Set it on both sides of that edge: in this example the laptop needs `"right"` with
the Mac's id, and the Mac `"left"` with the laptop's (live-tested with that layout 2026-12-23). While
the other machine isn't connected, Windows ignores the request and the cursor stays where it is, so
the setting can stay when you move to a PC that doesn't know it. A neighbour edge wins over a learned `windows_side`. While an app hides the cursor, the macOS bridge
only switches back once the cursor has really reached that edge. A game's mouse-look keeps it locked or warped to
the middle, so games don't switch, while a cursor hidden for typing (e.g. Ghostty's mouse-hide-while-typing) can
still leave. To get out of a game, free the cursor (usually Esc) or use MWB's switch hotkey.

The setting applies to every machine Windows controls, so update both bridges before turning it on.

## Locking both machines

Double-tapping Mouse Without Borders' own lock hotkey (in PowerToys'
settings, `HotKeyLockMachine` — not Windows' native `Win+L`, see below) on
Windows locks this machine too, within about half a second. Real MWB sends
that combo's own keys as an ordinary, very fast Keyboard-packet burst (all
down, then all up) right before locking itself — this bridge watches for
that unnaturally-fast timing and runs `omarchy-system-lock` in response, no
new packet type involved.

**Windows' native `Win+L` won't work for this, and can't be made to** — it's
a Windows-reserved shortcut handled by the OS almost instantly, before
PowerToys' own hook gets a chance to register a second press within the
double-tap window. If your `HotKeyLockMachine` is currently set to `Win+L`,
change it in PowerToys' Mouse Without Borders settings to something Windows
doesn't already reserve — the classic default, `Ctrl+Alt+Win+L`, works.
Confirmed live: the detection only checks that `Win` and `L` both appear
(down and up) within the burst, not the full combo, so it doesn't matter
if your configured combo adds other modifiers on top of those two.

## Optional: dismiss the screensaver on mouse movement

By default, Omarchy's screensaver (the decorative `ttfx` terminal animation,
`org.omarchy.screensaver` — **not** the actual authenticated lock screen,
which is unaffected) only dismisses on a keypress or a window-focus change,
not on raw cursor movement. That's a rough edge for this bridge's whole
point: control usually arrives here as a cursor move, with no keyboard
involved at all, so the screensaver could sit there indefinitely even while
you're actively mousing around.

An optional patch for this lives in [`screensaver-mouse-wake/`](screensaver-mouse-wake/)
in this repo. It's not installed automatically (unlike the daemon/systemd
setup above) because it edits a root-owned file from the `omarchy` package
— install it yourself:

```sh
bash screensaver-mouse-wake/install.sh
```

This will ask for your `sudo` password once. What it does:
- Patches `/usr/bin/omarchy-screensaver` to poll the cursor position a few
  times a second and dismiss as soon as it moves, in addition to the
  existing keyboard/focus checks.
- Symlinks `screensaver-mouse-wake/reapply.sh` into
  `~/.config/omarchy/hooks/post-update.d/`, so a future `omarchy update`
  that overwrites this file gets the patch reapplied automatically —
  **but only if the installed file still exactly matches the unpatched
  version this patch was built against** (`screensaver-mouse-wake/orig.sh`).
  If Omarchy has changed the script in some other way by then, it backs off
  and sends you a notification instead of blindly overwriting an unrelated
  upstream change.

### Optional: make the reapply fully automatic (no sudo prompt)

`reapply.sh` runs unattended from an update hook, so it can't prompt for
your password — by default, if an update reverts the file, it'll detect
that correctly but only get as far as sending you a notification asking you
to run the install command yourself. To let it actually reapply itself
silently, grant passwordless `sudo` for **exactly this one command**
(nothing broader):

```sh
echo 'YOUR_USERNAME ALL=(root) NOPASSWD: /usr/bin/install -m 755 /path/to/this/repo/screensaver-mouse-wake/patched.sh /usr/bin/omarchy-screensaver' \
  | sudo tee /etc/sudoers.d/mwb-screensaver-patch
sudo chmod 440 /etc/sudoers.d/mwb-screensaver-patch
sudo visudo -c   # validates syntax before trusting it
```

Replace `YOUR_USERNAME` and the repo path with your actual values (both
`reapply.sh`'s own `sudo -n install ...` call and this sudoers rule need to
reference the same real, resolved path this repo is checked out at — if you
ever move the checkout, update both). `visudo -c` at the end catches a typo
before it can break `sudo` entirely.

## Install on Linux (Omarchy)

1. Install the plugin, either way:

   - **Via Omarchy's own plugin command** (also reachable from its menu —
     search for "Add Plugin"): `omarchy plugin add
     https://github.com/AlanOne/mwb-bridge.git --enable`.
     This clones it, validates the manifest, and adds it to your bar
     layout for you.
   - **Manually**: check this repo out to
     `~/.config/omarchy/plugins/io.github.alanone.mwb-bridge/` (or symlink
     it there from wherever you cloned it), then add it to your bar
     layout in `~/.config/omarchy/shell.json` yourself:

     ```json
     {
       "id": "io.github.alanone.mwb-bridge"
     }
     ```

2. Reload the bar (or just wait for it to notice). The first time the
   widget loads, it automatically builds the daemon (needs a Rust
   toolchain installed; this can take a minute) and installs + enables its
   systemd `--user` service. The popup shows a status line while this is
   happening. Every load after the first just checks these are already in
   place and skips straight to normal status polling — it won't
   second-guess a Stop you clicked yourself.

3. Open the widget's popup (bar icon) and fill in the Security Key,
   Windows PC's IP or hostname, and a name for this machine, then hit
   **Save and restart**. The keyboard layout is detected automatically
   (via `hyprctl`) — no need to set it by hand.

### On the Windows side

Fully close PowerToys, hand-edit
`%LOCALAPPDATA%\Microsoft\PowerToys\MouseWithoutBorders\settings.json`
to add this machine to both `MachineMatrixString` and `MachinePool`
(name + the ID shown in the widget's popup), then relaunch. If your
machine is named `omarchy` with ID `987654321`, and the existing file
already has your Windows PC as `WINPC`/`123456789` in one slot — among
the many other properties already in the file:

```json
{
  "properties": {
    "MachineMatrixString": ["omarchy", "WINPC", "", ""],
    "MachinePool": { "value": "WINPC:123456789,omarchy:987654321,:,:" }
  }
}
```

`MachineMatrixString` position encodes physical left/right layout for
edge-crossing — put your machine on whichever side matches your actual
desk setup. If the PC's outer edge also leads to another machine, turn off
**Wrap mouse** in PowerToys' Mouse Without Borders settings (`WrapMouse`):
it joins the two ends of the layout. Get the order right first, since with
wrapping on, a machine listed on the wrong side can still be reached. If
Windows can't resolve this machine's name for
edge-crossing routing (a "cannot resolve IP address" toast), add either
an IP Mapping entry in PowerToys' own settings UI or a hosts-file entry
(`C:\Windows\System32\drivers\etc\hosts`) — neither was needed on the
network this was built on, but your router/DNS setup may differ.

**Letting Windows add the bridge itself** (both builds, off by default;
live-tested on the Mac 2026-11-24 with the Mac already in the pool, where
it's announced and nothing changes; a PC learning a new machine this way
not yet live-tested, Linux type-checked only): with
`"self_register": true` in the config (on the Mac, "Edit Config..." in the
menu bar, then "Restart App"; on Linux, edit config.json and restart the
service), the bridge announces itself after
each handshake the way real MWB machines do (a Heartbeat with its name),
and Windows adds a machine it doesn't know yet to `MachinePool` on its
own. Careful: when it learns a new machine this way, Windows also rewrites
`MachineMatrixString` to the pool's order, which can move machines already
in the layout, so check the layout in PowerToys' settings afterwards. A
machine already in the pool (under the same name, ignoring case) is left
alone, so it's harmless to leave on. The name has to survive the trip:
Windows reads names as plain ASCII, keeps 32 characters and can't store a
comma or colon, so a name such as `Alan’s Mac` would come back garbled and
look like a new machine. The bridge doesn't announce such a name (or an
empty one) and logs why instead: use letters, digits and dashes. A pool
that already holds four machines in the layout takes no fifth.

## Config files (written by the plugin, read by the daemon)

The plugin's popup writes `~/.local/share/omarchy-mwb-bridge/config.json`
and restarts the service to apply it — the daemon only reads this at
startup, there's no live-reload. It's safe for the service to start before
this file exists; the daemon just waits and retries every 5s. Editing it
by hand works just as well as using the popup:

```json
{
  "security_key": "your PowerToys Mouse Without Borders shared security key",
  "windows_ip": "your Windows PC's LAN IP or hostname:15101",
  "machine_name": "pick a name for this machine, e.g. its hostname",
  "machine_id": 987654321,
  "xkb_layout": "the XKB layout this machine's keyboard actually uses, e.g. us",
  "xkb_variant": "",
  "scroll_speed": 1.0
}
```

- `windows_ip` port is `15101` (**not** the default-assumed `15100` — see
  `daemon/PROTOCOL.md`). A hostname works fine instead of a raw IP
  (`TcpStream::connect` resolves it) — e.g. `WINPC.local:15101` if your
  Windows PC answers to mDNS (`getent hosts WINPC.local` to check). Worth
  using over a raw IP since IPs can change on DHCP renewal; a resolvable
  hostname doesn't.
- `machine_id` can be any number — the plugin picks a random one the first
  time it runs and reuses it after that. `machine_name`/`machine_id` must
  exactly match what you add to Windows' `MachinePool` setting (see above).
- `xkb_layout`/`xkb_variant` are filled in automatically by the plugin
  (`hyprctl getoption input:kb_layout -j` / `input:kb_variant -j`) every
  time you save — hand-editing them only matters if you're running the
  daemon without the plugin. See **Known bugs** above for why this alone
  doesn't guarantee correct typing on every layout.
- `other_windows_pcs` (optional) lists more Windows PCs, as on the Mac, see
  **More than one Windows PC** above. The popup doesn't show it, so edit the
  file for it.
- The file contains the shared key in plaintext — keep it `chmod 600`
  (the plugin does this after every save).
- `scroll_speed` is a plain multiplier on both vertical and horizontal
  scroll, default `1.0` (missing entirely on an older config defaults to
  the same). The baseline it multiplies already corrects for Windows'
  wheel-delta units being ~8x larger than what Wayland's virtual-pointer
  protocol expects — adjust this only to taste on top of that, e.g. `0.8`
  for a bit slower.

The daemon also writes live connection status to
`~/.local/share/omarchy-mwb-bridge/status.json` (`{connected, peer, detail,
updated_epoch}`) — this is what the bar widget polls for display. If what
Windows sends can't be decrypted, it says so there: the security key
differs, or PowerToys is older than v0.102.

Stopping or restarting the service while Windows controls this machine
hands control back to Windows first and lets go of every held key (tested
in a container 2026-12-23, not yet with a real PC).

## Reboots

The daemon auto-starts and reconnects to Windows with no interaction needed
on a reboot — confirmed via a real reboot's boot log: it started, handshook,
and was forwarding real packets within about 10 seconds of its systemd unit
firing. The one thing that still needs a human at the machine is anything
that has to happen *before* a graphical session exists at all — most
commonly a full-disk-encryption passphrase prompt, if your install uses one
(this one does), which looks similar to a login screen but is unrelated to
it and can't be bypassed by SDDM autologin or anything else software-side.
Past that point, everything is automatic.

## Layout

- `manifest.json`, `BarWidget.qml` — the Omarchy plugin (repo root, so it
  can be checked out directly as `~/.config/omarchy/plugins/<id>/`).
- `docs/plans/` — implementation plans; `2026-11-23-review-plan.md` holds
  the findings of two deep code reviews and the plan to act on them.
- `AGENTS.md` — notes for coding agents working on this repo: rules, how it
  works, setup on both platforms and the Linux gaps. `CLAUDE.md` just
  imports it.
- `daemon/protocol/` — the shared, OS-agnostic crate: `mwb_protocol`
  (crypto/framing/handshake primitives), `channel` (one encrypted
  connection, in the version the PC speaks), `vk_keycode` (Windows VK → Linux
  evdev translation), `input_handling`, `drag_drop`, `rich_text` (text with
  formatting), `big_path` (files and big clipboard content, both ways),
  `companion` and `companion_files` (the link to the Windows companion app
  and the files over it), `reconnect` (when to try which PC again), and
  `config` (reads `config.json`, writes `status.json`).
- `daemon/linux/src/bin/daemon.rs` — **the Linux daemon.** A persistent,
  auto-reconnecting client connection to Windows' message server, decoding
  Mouse/Keyboard packets into Wayland input (`daemon/linux/src/
  wayland_input.rs`); plus a listener on the same port for Windows' side
  of the connection pair (see `daemon/PROTOCOL.md` for why — it turned out
  not to be load-bearing, but is harmless to keep). `clipboard.rs` next to
  it syncs the clipboard and `companion.rs` is the link to the Windows
  companion app.
- `daemon/linux/live-test/run.sh` — runs the Linux daemon in a container,
  on a headless Wayland desktop against a stand-in for the Windows PC
  (`daemon/linux/tests/live.rs`). Works on a Mac too, it only needs Docker.
- `daemon/macos/` — the macOS menu-bar app (`src/main.rs`) and its
  packaging (`packaging/install.sh`, `Info.plist`, LaunchAgent template).
- `windows/companion/` — the optional Windows tray app that takes over file
  drag-and-drop and file copy (C#, .NET 8), with `install.ps1` (run on the
  PC), `install.sh` (run on the Mac, over SSH) and `setup.ps1` (run on the
  PC by both). Its icons (`icon.ico` for the app, `tray-light.ico` and
  `tray-dark.ico` for the tray) are drawn by `make-icon.py`. `windows/companion-tests/` checks its protocol code.
- `daemon/PROTOCOL.md` — the full reverse-engineered wire protocol spec,
  plus everything learned about Windows-side state (the Matrix/MachinePool
  UI persistence bug, DNS/IP-mapping quirks, keyboard-layout translation).
  Read this before changing any of the crypto/framing/handshake/keymap
  code.
- `daemon/linux/systemd/mwb-omarchy-bridge.service` — a reference unit for
  building and running the daemon manually (`cd daemon && cargo build
  --release -p mwb_omarchy_bridge`, which lands the binary at
  `daemon/target/release/daemon` —
  matching this template's `ExecStart`). The plugin's own automatic setup
  doesn't use this file; it generates an equivalent unit itself, pointing
  at wherever it actually built the binary (`~/.cache/omarchy-mwb-bridge-
  build/release/daemon`, kept outside `daemon/` so a build doesn't spam
  Quickshell's file-watcher with the thousands of files a Rust build
  writes).
