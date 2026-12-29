# Agent notes

Read this before working in this repo. `README.md` is the user-facing guide
and `daemon/PROTOCOL.md` is the reverse-engineered wire protocol. Read
PROTOCOL.md before touching any crypto, framing, handshake or keymap code.

## Rules

- **Commit and push every finished change.** After each finished change,
  commit it and push to `master` without asking first. Don't leave work
  uncommitted or unpushed between changes.
- **Keep the README up to date with every commit.** Every commit must leave
  `README.md` accurate. When a change adds, changes or removes behavior, a
  requirement, a config field or a file path, update the README in the same
  commit, not in a later catch-up. Before committing, check the parts a
  change can affect: the status lines, **Known bugs**, the config docs, the
  **Layout** paths and any caveats the change makes stale. Keep this file
  accurate the same way, including the Linux gaps list below.
- **Reinstall the companion on both PCs after changing it.** Whenever a
  commit changes `windows/companion/` (or the shared protocol in a way the
  companion needs), push it and then reinstall on both PCs without asking:
  AlanOnePC with `windows/companion/install.sh alanonepc`, and CHP-ALANJ
  through a T3 task on its linked environment that runs `git pull` and
  `install.ps1 -InstallSdk` in its checkout (see below). Check each ends up
  running in the user's session and its log shows the bridge connecting.
- **Batch outside code reviews.** Run one review per finished phase, not one
  per feature or fix, and check small follow-up fixes yourself.
- **Say what was live-tested.** Mark features as live-tested (with the date)
  only after trying them against a real Windows PC, and say "type-checked
  only" when that's all that happened.

## What this is

A bridge that lets a Windows PC running Microsoft PowerToys' **Mouse Without
Borders** (MWB) control other machines that MWB doesn't support: an Omarchy
(Hyprland) Linux machine and a Mac. The Windows keyboard and mouse drive the
other machine (edge-crossing or MWB's switch hotkeys), and the clipboard,
files and lock-screen double-tap carry across. The mainstream tools
(Synergy, Barrier, Input Leap, Deskflow) don't work on Hyprland because its
portal lacks the `RemoteDesktop` interface they need.

Each bridge pretends to be an MWB machine: it connects to Windows' MWB
message server, does MWB's handshake and per-connection AES encryption, and
turns MWB's Mouse/Keyboard packages into local input.

## How it works

`daemon/` is a Cargo workspace with three crates:

- `daemon/protocol/` (`mwb_protocol`): everything OS-agnostic. Crypto
  (`channel.rs` speaks v0.102 and v0.103+, whichever the PC does),
  framing, handshake, clipboard chunking, file-transfer framing,
  files and big clipboard content (`big_path.rs`, and `companion_files.rs`
  for the Windows companion), reconnecting (`reconnect.rs`),
  Mouse/Keyboard decoding (`input_handling.rs`), Windows VK to evdev
  translation (`vk_keycode.rs`), drag-and-drop packages (`drag_drop.rs`),
  text with formatting (`rich_text.rs`) and
  the JSON config/status format (`config.rs`). Both platform builds use it
  unchanged.
- `daemon/linux/` (`mwb_omarchy_bridge`, binary `daemon`): injects input
  through Hyprland's wlroots protocols (`zwlr_virtual_pointer_v1`,
  `zwp_virtual_keyboard_v1`) in `wayland_input.rs`, syncs the clipboard
  with `wl-copy`/`wl-paste` (`clipboard.rs`) and copies files through the
  Windows companion (`companion.rs`). Runs as the systemd user service
  `mwb-omarchy-bridge.service`, managed by the Omarchy bar-widget plugin at
  the repo root (`manifest.json`, `BarWidget.qml`).
- `daemon/macos/` (`mwb_mac_bridge`): injects input with Core Graphics
  `CGEventPost` (`cg_input.rs`), and is its own menu-bar app (`tray.rs`)
  packaged as `MWB Mac Bridge.app` and started by a LaunchAgent.

`windows/companion/` is an optional C# (.NET 8, WinForms) tray app for the
Windows PC that takes over file drag-and-drop from PowerToys (whose
"Transfer file" must then be off): multi-file drags both ways, and drops
into any Windows app. File copies go through it from both the Mac and
Linux: the Mac has the one "control" connection, Linux connects with the
"copies" role, next to it. The bridge connects to it on port 15102 with MWB's
v0.102 encryption (whatever PowerToys itself is on); `daemon/protocol/src/companion.rs` and
`windows/companion/Protocol.cs` are the two ends of that protocol and must
stay in step. Build it on the Mac with the .NET 8 SDK (`~/.dotnet/dotnet
build -c Release` in that folder) and install it with
`windows/companion/install.sh <ssh-host>`, or on the PC itself with
`windows\companion\install.ps1` (`-InstallSdk` adds a user-level .NET 8 SDK).
It reads the security key from MWB's own `settings.json` (`SecurityKey`,
stored in plain text), unless `%APPDATA%\MwbBridgeCompanion\config.json`
sets one. AlanOnePC is reachable as the SSH host `alanonepc` (PowerShell
shell); CHP-ALANJ is updated through its T3 linked environment, with this repo
checked out at `C:\Users\Alan\Work\mwb-bridge` (install
there with `install.ps1 -InstallSdk`: it has no machine-wide .NET 8, so the
runtime gets bundled, and its NuGet config lists no sources, hence the
explicit `--source`). A GUI app has to
be started in the user's session, which setup.ps1 does with a logon
scheduled task (or a Startup shortcut without admin). Its log is
`%LOCALAPPDATA%\MwbBridgeCompanion\companion.log`.

Network facts that matter:

- Windows' message server is on port **15101** (not 15100). The clipboard and
  file server is on 15100.
- **PowerToys v0.102 or newer is required.** v0.103 replaced v0.102's
  AES-CBC streams with AES-GCM records, one Handshake each way without acks,
  and an explicit end to every transfer. Neither speaks the other's version,
  but both send first, so `Channel::open` waits for the PC's first bytes and
  picks. When a PowerToys update breaks the bridge, diff
  `src/modules/MouseWithoutBorders/App` between the two release tags first.
- Windows opens a message connection of its own back to the bridge (port
  15101), but all input, clipboard and drag traffic runs over the one the
  bridge made. To pull clipboard data or a file from us it sends a
  `ClipboardAsk` (type 78), and we connect to its port 15100 and push. See
  PROTOCOL.md's ClipboardAsk section.
- Windows must list the bridge in `MachineMatrixString` and `MachinePool` in
  `%LOCALAPPDATA%\Microsoft\PowerToys\MouseWithoutBorders\settings.json`
  (hand-edited with PowerToys closed; its settings UI doesn't save this
  reliably). The bridge's `machine_name` and `machine_id` must match.

## Setting it up on Linux (Omarchy)

1. Install the plugin: `omarchy plugin add
   https://github.com/AlanOne/mwb-bridge.git --enable`, or
   check the repo out (or symlink it) to
   `~/.config/omarchy/plugins/io.github.alanone.mwb-bridge/` and add
   `{ "id": "io.github.alanone.mwb-bridge" }` to the bar layout in
   `~/.config/omarchy/shell.json`.
2. Reload the bar. On first load the widget runs `cargo build --release -p
   mwb_omarchy_bridge --target-dir ~/.cache/omarchy-mwb-bridge-build`
   (needs a Rust toolchain), writes
   `~/.config/systemd/user/mwb-omarchy-bridge.service` and enables it.
3. In the widget's popup, fill in the security key, the Windows host and
   port (e.g. `WINPC.local:15101`) and a machine name, then **Save and
   restart**. The keyboard layout is read from `hyprctl` automatically.
4. Add the machine on the Windows side (see above).

Files and commands:

- Config: `~/.local/share/omarchy-mwb-bridge/config.json` (read only at
  startup, so restart after editing). Status:
  `~/.local/share/omarchy-mwb-bridge/status.json`.
- Logs: `journalctl --user -u mwb-omarchy-bridge.service -f`.
- Restart: `systemctl --user restart mwb-omarchy-bridge.service`.
- Needs `wl-clipboard`, which Omarchy ships.

## Setting it up on macOS

1. `bash daemon/macos/packaging/install.sh` builds the release binary,
   assembles `~/Applications/MWB Mac Bridge.app`, signs it with a stable
   self-signed certificate (`mwb-mac-bridge-dev`, created on first run, may
   ask for the login keychain password once), installs the "Slovenian
   (Windows)" keyboard layout and loads the LaunchAgent
   `~/Library/LaunchAgents/com.alanone.mwb-mac-bridge.plist`. Re-run it after
   every change to rebuild and reinstall in place.
2. One-time manual steps: add the app under System Settings > Privacy &
   Security > Accessibility (without it, input silently does nothing), and
   pick the "Slovenian (Windows)" input source.
3. Fill in the main fields from the menu bar icon's "Settings..." (it saves
   and restarts the app), or anything else in config.json with "Edit
   Config...", then "Restart App".
4. Add the Mac on the Windows side (see above).

Files and commands:

- Config: `~/Library/Application Support/mwb-mac-bridge/config.json`
  (same fields as Linux, `other_windows_pcs` included, plus `windows_keys`,
  `terminal_apps`, `windows_keys_off_apps` and `clipboard_sync`; `xkb_*` are
  ignored).
  Status: `status.json` in the same folder.
- Logs: `~/Library/Logs/mwb-mac-bridge/mwb-mac-bridge.log` and
  `mwb-mac-bridge.err.log`. Past 5 MB each becomes `.log.old` and starts
  over.
- Stop: the menu's Quit (a clean exit, which the LaunchAgent doesn't
  restart; a crash or "Restart App", which exits with code 1, is), or
  `launchctl bootout gui/$(id -u)/com.alanone.mwb-mac-bridge`. Start again
  with `launchctl kickstart gui/$(id -u)/com.alanone.mwb-mac-bridge` (after
  Quit), by re-running `install.sh` or with `launchctl bootstrap gui/$(id -u)
  ~/Library/LaunchAgents/com.alanone.mwb-mac-bridge.plist`.
- The menu's Disconnect keeps the bridge off Windows (it hands control
  back first) until Connect, remembered in a `disconnected` file next to
  config.json.
- Quick run without installing: `cargo run -p mwb_mac_bridge` in `daemon/`.

## Building and checking

From `daemon/`:

- `cargo test -p mwb_protocol` runs the shared protocol tests.
- `cargo test -p mwb_mac_bridge` runs the macOS tests (on a Mac).
- `~/.dotnet/dotnet run` in `windows/companion-tests/` checks the Windows
  companion's protocol code (it runs on the Mac too).
- `cargo check -p mwb_omarchy_bridge --target x86_64-unknown-linux-gnu`
  type-checks the Linux build from a Mac.
- `daemon/linux/live-test/run.sh` runs the Linux build in Docker, on a Mac
  too: its unit tests, and the real daemon on a headless sway desktop
  against a stand-in for the Windows PC and its companion
  (`linux/tests/live.rs`), on v0.103 and v0.102 encryption. `run.sh live`
  skips the unit tests. Extend it with every Linux change. It isn't
  Hyprland or a real PC, so say "tested in a container" for what it covers
  and "type-checked only" for the rest until tried on the Omarchy machine.
  That one has no SSH, so Alan updates it: `git pull --ff-only`, the `cargo
  build` from the Linux setup above with `--locked`, restart the service,
  then `omarchy restart shell` for the widget.

## Lessons from debugging

- **Don't trust PowerToys' toasts.** "Connected" and "Control switched to X"
  show up even when nothing works. Look for real Mouse/Keyboard packets in
  the bridge's log instead.
- **Suspect Windows' settings before the protocol.** After a good handshake
  with no input, check `MachineMatrixString` and `MachinePool` first.
- **To debug keys on the Mac**, log modifiers and shortcuts to stderr for a
  while, never plain typing. Stderr goes to `mwb-mac-bridge.err.log`.
- **Check the test itself.** Cmd+Shift+3 saves a screenshot to a file, only
  Cmd+Ctrl+Shift+3 copies it. A terminal can also swallow AltGr characters
  (Ghostty's `macos-option-as-alt = true` does).
- **To time a suspend on Linux**, read `journalctl -k`: `systemctl suspend`
  returns before the machine sleeps.

## Decisions

- The bridge is feature complete (2026-09-29). Work on it for a reported bug
  or a new request, and don't propose features unasked.
- Clipboard items that password managers mark as private are still synced.
  Skipping them was considered and dropped (2026-12-23).

## Linux gaps compared with macOS

Most work since early November 2026 went into the macOS build. On Linux:

- **Partly live-tested.** It runs end to end with a real v0.103 PC and
  next to the Mac (2026-12-23), and connects to the companion. Only tested
  in a container against a stand-in so far: v0.102, file copies through the
  companion, answering `ClipboardAsk`, moving between several Windows PCs,
  and handing control back when the service stops.
- **No drag-and-drop** in either direction. On Wayland this needs a real
  drag source under the cursor, which is the hardest item here.
- **Plain text only.** The Mac syncs HTML and RTF next to the text both
  ways (`rich_text.rs`, shared). Linux sends and applies just the text,
  since `wl-copy` offers one type at a time.
- **No big-image downscaling** for Linux to Windows (the Mac also sends a
  shrunken copy of images over 1 MB at once). Only needed if a real Windows
  doesn't fetch the full-size one.
- **No transfer progress or cancel here.** Copies through the companion can
  be watched and cancelled on the PC only, the bar widget shows neither.
- **No clipboard pause and no failure notifications.** The Mac's menu can
  pause clipboard sync (`clipboard_sync`), and it shows a notification when
  a copy or drag didn't get through.
- **The Windows cursor stays parked** at the top middle of the primary
  screen while Linux has control. The companion only puts it back where it
  left when told where (`LEFT_AT` on the control connection), which just
  the Mac does.
- **No Disconnect.** The Mac's menu can keep the bridge off Windows until
  Connect. On Linux, stop the service instead, which hands control back too.

Already on both, so no porting needed: several Windows PCs, the "key or
protocol mismatch" status, logging of unhandled package types, fast reconnect after sleep (Linux
uses logind's `PrepareForSleep`, the Mac a wall-clock watchdog), relative
mouse mode with `windows_side` and `neighbors`, the lock-both-machines
double-tap, keeping the screen on while Windows is in use (MWB's `Awake`
packages: the Mac declares user activity, Linux holds a `systemd-inhibit`
idle lock), media and extra keys, and `self_register`. The Mac's
wired-over-Wi-Fi preference, Windows-style key remapping, staying awake on
power while connected, and its menu bar's Settings window, link line and
"Reconnect Now" are Mac-specific and not needed on Linux (the Omarchy
widget is its settings UI).
