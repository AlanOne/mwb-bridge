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

- [ ] Windows' reverse connection writes the Mac's connection status.
- [x] A cancelled or failed Mac to Windows transfer leaves its files in the
      PC's temp folder, and one locked folder stops all pruning.
- [x] An offer over the 4 MiB frame limit (about 41,000 long names) drops
      the companion link.
- [x] A failed control send on the companion leaves a broken stream in use.
- [ ] Linux: `percent_decode` panics on a raw `%` before a multi-byte
      character.
- [ ] Win+click and Win+scroll on the Mac also open Spotlight.
- [x] `setup.ps1` can take an old "Listening" log line for a new one.
- [ ] Quit and Restart App can exit with keys or buttons still held.
- [ ] Old transfer folders are deleted on the input thread.
- [ ] Reconnecting tries addresses one by one, 3s each.
- [ ] The companion link only retries every 5s.
- [ ] The Mac's logs are never trimmed.
- [ ] A drag from the Mac let go on Windows before the companion has
      started it sticks to the cursor until the next click (found by the
      batch 1 review).
- [ ] Stale docs: "Windows never opens a connection back", old header
      comments.

## Batch 3: Mac features

- [ ] A notification when a transfer fails.
- [ ] Configurable terminal apps, and apps where Windows-style keys are off.
- [ ] Pausing clipboard sync from the menu.

## Batch 4: formatted text

- [ ] HTML and RTF next to the plain text, both ways.

## Batch 5: Linux catch-up

- [ ] `ClipboardAsk`, several PCs, HTML-only copies, diagnostics, handing
      control back, and a companion client for file copies. Drag-and-drop
      on Wayland stays a separate project. The build can only be
      type-checked and unit-tested from here.
