# Review findings and implementation plan (2026-12-23)

A read of the whole repo at `1813857`, with the main suspicions reproduced
or measured in a scratch copy. Each batch is implemented, tested, reviewed
by a fresh reviewer, fixed, committed and installed before the next starts.
Dropped by Alan: not sending clipboard items marked as private by password
managers.

## Batch 1: clipboard correctness and small files

- [x] Copying again what last came from Windows isn't sent (text, images,
      files, on both bridges). Reproduced.
- [x] Copies made while disconnected are sent at the next connect, however
      old, and to whichever PC that is.
- [x] A slow PowerToys pull lands over something newer, and two pulls of
      the same file name write the same file.
- [x] The companion gives a Mac transfer 2s to be registered, which
      includes creating every file of the offer.
- [x] Every received file is flushed to disk on its own: 1,000 files of
      8 KB took 4.8s, 0.1s without. Same on Windows.

Its review also found, fixed in the same commit: files from Windows with
accented letters in their name (`č`, `š`, `ž`) went straight back to
Windows, since macOS hands such names back in another form; and clipboard
content from Windows was decoded and written on the input thread.

## Batch 2: other bugs and speed-ups

The ticked ones were done with batch 1, in the same code.
Low findings fixed along the way: empty files over the PowerToys path are
reported as skipped, config.json and status.json are written in one step,
`open` children don't stay around, long file lists aren't logged whole. Its review also
found, fixed too: the companion link staying on Wi-Fi after the bridge moved
to the cable, a drag's offer overtaking the message that control left the
Mac, clipboard content read while Windows' was being written going back to
Windows, and `wl-paste` waiting forever for a frozen app on Linux.

- [x] Windows' reverse connection writes the Mac's connection status.
- [x] A cancelled or failed Mac to Windows transfer leaves its files in the
      PC's temp folder, and one locked folder stops all pruning.
- [x] An offer over the 4 MiB frame limit (about 41,000 long names) drops
      the companion link.
- [x] A failed control send on the companion leaves a broken stream in use.
- [x] Linux: `percent_decode` panics on a raw `%` before a multi-byte
      character.
- [x] Win+click and Win+scroll on the Mac also open Spotlight.
- [x] `setup.ps1` can take an old "Listening" log line for a new one.
- [x] Quit and Restart App can exit with keys or buttons still held.
- [x] Old transfer folders are deleted on the input thread.
- [x] Reconnecting tries addresses one by one, 3s each.
- [x] The companion link only retries every 5s.
- [x] The Mac's logs are never trimmed.
- [x] A drag from the Mac let go on Windows before the companion has
      started it sticks to the cursor until the next click (found by the
      batch 1 review).
- [x] Stale docs: "Windows never opens a connection back", old header
      comments.

## Batch 3: Mac features

Its review also found, fixed too: a pause that didn't stop file copies
already on their way, problems with copies only meant for the Mac itself
being shown (they now wait until control goes over), one wrong type in an
app list keeping the whole config from loading, Windows' reasons for not
sending something being dropped, unreadable files arriving empty, and the
companion not hearing that the bridge's connection dropped mid-drag.

- [x] A notification when a transfer fails.
- [x] Configurable terminal apps, and apps where Windows-style keys are off.
- [x] Pausing clipboard sync from the menu.

## Batch 4: formatted text

Its review also found, fixed too: formatting lost when something was copied
while the clipboard was being read, HTML with many `&` taking minutes, big
copies packed several times over, comments and scripts taken for the page's
body, Excel's borders, and unreadable content from Windows only being logged.

- [x] HTML and RTF next to the plain text, both ways.

## Batch 5: Linux catch-up

Its review also found, fixed too: a file copied while moving between PCs
going to the last PC's companion (on the Mac as well), another PC's
connection changing which machine the bridge thinks it talks to, a log line
every few seconds with an older companion, input waiting for a long list of
files to be sent, and names too long for the disk.

- [x] `ClipboardAsk`, several PCs, diagnostics, handing control back, and
      a companion client for file copies. Drag-and-drop on Wayland stays a
      separate project. Tested in a container against a stand-in for Windows
      (`daemon/linux/live-test/run.sh`), then live-tested on the Omarchy
      machine with a real v0.103 PC the same day. File copies and v0.102
      are still container-tested only.
