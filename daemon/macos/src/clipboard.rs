// Windows <-> macOS clipboard sync: text, images and files, both ways.
// Text and images up to about 1MB go over the message connection (the small
// path). Bigger ones, and files, go over a connection of their own to
// Windows' clipboard-server port (the big path), or, for files, through the
// companion when it's connected. See PROTOCOL.md's clipboard sections.
//
// Uses `arboard` (NSPasteboard) for clipboard access and the `image` crate
// for PNG<->RGBA conversion. The wire payload is raw-DEFLATE-wrapped
// UTF-16LE for text and a plain PNG file for images, both handled by the
// shared `mwb_protocol` crate: only clipboard access and codec conversion
// are macOS-specific.

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use arboard::{Clipboard, ImageData};
use image::ExtendedColorType;
use image::codecs::png::PngEncoder;
use image::ImageEncoder;
use mwb_protocol::big_path::{self, FILE_LISTEN_PORT, Item, open_pull, safe_file_name, windows_clipboard_addr};
use mwb_protocol::clipboard_sync::Synced;
use mwb_protocol::config::Config;
use mwb_protocol::mwb_protocol::*;
use mwb_protocol::rich_text::{MAX_TEXT_WITH_FORMATTING, RichText};
use objc2_app_kit::{NSPasteboard, NSPasteboardTypeHTML, NSPasteboardTypeRTF, NSPasteboardTypeString};
use objc2_foundation::{NSData, NSString};

/// Something copied here, and when, so it isn't sent long after.
pub struct LocalCopy {
    pub at: SystemTime,
    /// The stretch of syncing it was made in (see `sync_stretch`).
    pub stretch: u64,
    pub event: ClipboardEvent,
}

pub enum ClipboardEvent {
    /// Encoded for Windows, and what it is for the log.
    Text { payload: Vec<u8>, summary: String },
    Image(Vec<u8>),    // PNG bytes, small-path (<1MB)
    // An image too big for the small path: a downscaled copy that fits it
    // (sent at once, so something arrives even if Windows never fetches
    // the rest), and the full-size PNG written to a file, offered over the
    // big path to replace it.
    BigImage { preview: Option<Vec<u8>>, path: PathBuf },
    Files(Vec<PathBuf>), // a Finder file copy, sent big-path
}

/// Big-path content waiting for Windows to fetch it, either by connecting
/// to our port 15100 or, in practice, by asking us to push it (ClipboardAsk).
#[derive(Clone, Debug)]
pub enum Outbound {
    /// A clipboard image too big for the small path, as a PNG file.
    Image(PathBuf),
    /// Files dragged from this Mac to Windows, sent one after another.
    Files(Vec<PathBuf>),
}

/// What `outbound` sends, one item per transfer.
fn outbound_items(outbound: &Outbound) -> Vec<Item> {
    match outbound {
        Outbound::Image(path) => vec![big_path::image_item(path)],
        Outbound::Files(paths) => paths.iter().map(|p| big_path::file_item(p)).collect(),
    }
}

/// What a clipboard change left on the clipboard, as the watcher reads it.
#[derive(Clone)]
enum Content {
    Text(RichText),
    /// Width, height and decoded RGBA pixels, *not* PNG container bytes: see
    /// `decode_image`'s doc comment for why the comparison
    /// has to happen on pixels.
    Image(usize, usize, Vec<u8>),
    Files(Vec<PathBuf>),
}

impl PartialEq for Content {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            // Not by the formatting, which doesn't come back from the
            // pasteboard just as it was put there.
            (Self::Text(a), Self::Text(b)) => a.text == b.text,
            (Self::Image(aw, ah, a), Self::Image(bw, bh, b)) => (aw, ah, a) == (bw, bh, b),
            // The pasteboard hands back `č` as `c` and a combining caron,
            // where Windows' names have the one character.
            (Self::Files(a), Self::Files(b)) => a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a == b || composed(a) == composed(b)),
            _ => false,
        }
    }
}

/// `path` with its accented letters as single characters.
pub(crate) fn composed(path: &std::path::Path) -> String {
    objc2_foundation::NSString::from_str(&path.to_string_lossy()).precomposedStringWithCanonicalMapping().to_string()
}

/// Shared state between the client connection's receive loop, the file-
/// server listener (port 15100), and the local clipboard-watcher thread.
#[derive(Clone)]
pub struct ClipboardShared {
    // What the watcher doesn't send (back) to Windows.
    synced: Arc<Mutex<Synced<Content>>>,
    pending_outbound: Arc<Mutex<Option<Outbound>>>,
    // Windows' own machine ID, learned from the Src field of anything it's
    // sent us — needed to address a MachineSwitched package directly to it
    // (see `announce_big_image`).
    peer_machine_id: Arc<Mutex<Option<u32>>>,
}

impl ClipboardShared {
    pub fn new() -> Self {
        Self {
            synced: Arc::new(Mutex::new(Synced::new(None))),
            pending_outbound: Arc::new(Mutex::new(None)),
            peer_machine_id: Arc::new(Mutex::new(None)),
        }
    }

    /// Puts `ready` from Windows on the clipboard, in a way the watcher
    /// won't take for a copy made here.
    fn apply(&self, ready: Ready, arrival: u64) {
        match self.synced.lock().unwrap().apply(ready.content, ready.write) {
            Ok(()) => println!("(clipboard: {} from Windows is on the clipboard)", ready.what),
            Err(e) => {
                eprintln!("(clipboard: couldn't put {} from Windows on the clipboard: {e})", ready.what);
                crate::notify::copy_problem(&crate::notify::FROM_WINDOWS, arrival, "Copy from Windows failed", &format!("Couldn't put it on the clipboard: {e}"));
            }
        }
    }

    /// Called from the client connection's receive loop for every package
    /// carrying a `Src`, so a later big-path announcement can address
    /// Windows directly (see `announce_big_image`'s doc comment on why).
    pub fn note_peer_machine_id(&self, src_id: u32) {
        if src_id != 0 && src_id != ID_ALL {
            *self.peer_machine_id.lock().unwrap() = Some(src_id);
        }
    }
}

/// Goes up by one with every pause and every resume: odd while paused.
static SYNC: AtomicU64 = AtomicU64::new(0);
/// The pasteboard's change count when syncing was last resumed.
static RESUMED_AT: AtomicIsize = AtomicIsize::new(0);
/// The state behind the running watcher, for `set_sync`.
static WATCHED: std::sync::OnceLock<ClipboardShared> = std::sync::OnceLock::new();

/// Which stretch of syncing the clipboard with Windows this is, or `None`
/// while it's paused from the menu bar. Whatever is copied, on either
/// machine, only goes to the other within the stretch it was copied in: so
/// nothing copied before or during a pause gets there after it. Drags aren't
/// affected.
pub fn sync_stretch() -> Option<u64> {
    let sync = SYNC.load(Ordering::SeqCst);
    (sync % 2 == 0).then_some(sync)
}

pub fn sync_on() -> bool {
    sync_stretch().is_some()
}

/// Pauses or resumes syncing (the menu bar's "Clipboard sync").
pub fn set_sync(on: bool) {
    if on == sync_on() {
        return;
    }
    if on {
        // Before syncing is on, for the watcher to find.
        RESUMED_AT.store(pasteboard_change_count(), Ordering::SeqCst);
        if let Some(shared) = WATCHED.get() {
            shared.synced.lock().unwrap().forget();
        }
    }
    // Unless another thread was first.
    let _ = SYNC.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |sync| ((sync % 2 == 0) != on).then_some(sync + 1));
    // Windows may still ask for the last copy, or be getting it: too late.
    copied();
    // Nor does anyone need to hear that an earlier one didn't get here.
    crate::notify::copied(&crate::notify::FROM_WINDOWS, latest_arrival());
    if !on && let Some(link) = crate::companion::link() {
        // On a thread: this is the menu's, and telling the companion can
        // take a while.
        std::thread::spawn(move || link.cancel_copies());
    }
}

/// Something copied on Windows that's on its way to this clipboard. Big
/// content takes a while to arrive, on a thread of its own: it mustn't land
/// over anything copied since, on either machine.
#[derive(Clone, Copy)]
pub struct Arrival {
    id: u64,
    pasteboard: isize,
    /// The stretch of syncing it was copied in, `None` if that was paused.
    stretch: Option<u64>,
}

static LATEST_ARRIVAL: AtomicU64 = AtomicU64::new(0);

/// Content from Windows, decoded and ready to go on the clipboard.
struct Ready {
    /// As the watcher will find it there.
    content: Content,
    write: Box<dyn FnOnce() -> Result<(), arboard::Error>>,
    /// For the log.
    what: String,
}

type Decode = Box<dyn FnOnce() -> Option<Ready> + Send>;

impl Arrival {
    /// Call as soon as Windows says there's something, not once it's here.
    pub fn begin() -> Self {
        let pasteboard = pasteboard_change_count();
        let id = LATEST_ARRIVAL.fetch_add(1, Ordering::SeqCst) + 1;
        crate::notify::copied(&crate::notify::FROM_WINDOWS, id);
        Self { id, pasteboard, stretch: sync_stretch() }
    }

    /// Whether syncing hasn't been paused since it was copied.
    fn still_synced(&self) -> bool {
        self.stretch.is_some() && self.stretch == sync_stretch()
    }

    /// It didn't get here. Nobody misses it if something newer was copied
    /// meanwhile, or syncing was paused.
    pub fn failed(&self, why: &str) {
        if self.still_synced() && LATEST_ARRIVAL.load(Ordering::SeqCst) == self.id && pasteboard_change_count() == self.pasteboard {
            crate::notify::copy_problem(&crate::notify::FROM_WINDOWS, self.id, "Copy from Windows failed", why);
        }
    }

    /// Has the clipboard thread put what `decode` gives on the clipboard,
    /// unless something newer was copied by then. That thread does all of
    /// these, in order: decoding a big image and writing it takes long
    /// enough to stall the mouse on the input thread.
    fn put(self, shared: &ClipboardShared, decode: impl FnOnce() -> Option<Ready> + Send + 'static) {
        static CLIPBOARD_THREAD: std::sync::OnceLock<Sender<(Arrival, ClipboardShared, Decode)>> = std::sync::OnceLock::new();
        let thread = CLIPBOARD_THREAD.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::channel::<(Arrival, ClipboardShared, Decode)>();
            std::thread::spawn(move || {
                let mut writes = OwnWrites::default();
                for (arrival, shared, decode) in rx {
                    objc2::rc::autoreleasepool(|_| {
                        // Decoded first: anything copied here meanwhile is
                        // newer, and the check right before writing sees it.
                        let Some(ready) = decode() else {
                            arrival.failed("What Windows sent couldn't be read");
                            return;
                        };
                        let what = ready.what.clone();
                        if !arrival.still_synced() {
                            println!("(clipboard: syncing was paused, not putting {what} from Windows on the clipboard)");
                            return;
                        }
                        if !writes.put(arrival, pasteboard_change_count, || shared.apply(ready, arrival.id)) {
                            println!("(clipboard: {what} from Windows arrived after something newer was copied: not putting it on the clipboard)");
                        }
                    });
                }
            });
            tx
        });
        let _ = thread.send((self, shared.clone(), Box::new(decode)));
    }
}

/// The clipboard thread's own last write, as change counts before and
/// after it, to tell it from a copy made here.
#[derive(Default)]
struct OwnWrites {
    last: Option<(isize, isize)>,
}

impl OwnWrites {
    /// Runs `put` if `arrival` is still the latest and nothing was copied
    /// here since it began. Whether it ran.
    fn put(&mut self, arrival: Arrival, change_count: impl Fn() -> isize, put: impl FnOnce()) -> bool {
        let now = change_count();
        // An earlier arrival may have been written after this one began.
        let only_our_write = self.last.is_some_and(|(before, after)| now == after && arrival.pasteboard >= before);
        if LATEST_ARRIVAL.load(Ordering::SeqCst) != arrival.id || !(now == arrival.pasteboard || only_our_write) {
            return false;
        }
        put();
        self.last = Some((now, change_count()));
        true
    }
}

/// Something small from Windows, all here already (`kind` is the package
/// type it came as): puts it on the clipboard.
pub fn apply_small(kind: u8, bytes: Vec<u8>, shared: &ClipboardShared) {
    // Also newer than anything big still on its way.
    Arrival::begin().put(shared, move || match kind {
        PACKAGE_TYPE_CLIPBOARD_TEXT => decode_text(&bytes),
        PACKAGE_TYPE_CLIPBOARD_IMAGE => decode_image(&bytes),
        _ => None,
    });
}

impl Default for ClipboardShared {
    fn default() -> Self {
        Self::new()
    }
}

fn cache_dir() -> PathBuf {
    let home = std::env::var("HOME").expect("HOME not set");
    PathBuf::from(home).join("Library/Caches/mwb-mac-bridge")
}

/// Decodes text as Windows sends it, with its formatting.
fn decode_text(payload: &[u8]) -> Option<Ready> {
    match RichText::decode(payload) {
        Ok(rich) => Some(Ready {
            what: rich.summary(),
            content: Content::Text(rich.clone()),
            write: Box::new(move || write_text(&NSPasteboard::generalPasteboard(), &rich)),
        }),
        Err(e) => {
            eprintln!("(clipboard: ignoring text from Windows: {e})");
            None
        }
    }
}

/// Puts text on a pasteboard, plain and in each format it has: the app
/// it's pasted in takes the one it likes best.
fn write_text(pasteboard: &NSPasteboard, rich: &RichText) -> Result<(), arboard::Error> {
    objc2::rc::autoreleasepool(|_| {
        pasteboard.clearContents();
        // SAFETY: AppKit's own constants.
        let (html, rtf, string) = unsafe { (NSPasteboardTypeHTML, NSPasteboardTypeRTF, NSPasteboardTypeString) };
        if let Some(content) = &rich.rtf {
            pasteboard.setData_forType(Some(&NSData::with_bytes(content.as_bytes())), rtf);
        }
        if let Some(content) = &rich.html {
            pasteboard.setString_forType(&NSString::from_str(content), html);
        }
        // The one that counts: whatever can't take the others takes this.
        if pasteboard.setString_forType(&NSString::from_str(&rich.text), string) {
            Ok(())
        } else {
            Err(arboard::Error::Unknown { description: "macOS didn't take the text".into() })
        }
    })
}

/// Decodes a clipboard image from Windows.
/// Real MWB's wire payload for `ClipboardImage` is a plain PNG file
/// verbatim, no wrapper/compression (confirmed on the Linux build from
/// source: `image.Save(stream, ImageFormat.Png)`) — decoded here via the
/// `image` crate into the raw RGBA bytes `arboard`'s `set_image` wants
/// (unlike `wl-copy`, which took the PNG bytes directly — NSPasteboard's
/// Rust API here works in decoded pixels, not an arbitrary MIME payload).
///
/// Records the *decoded pixels*, not the PNG bytes, as what was applied —
/// real bug found live, 2026-09-23: `arboard`'s `get_image()` only ever
/// returns decoded RGBA, never the original PNG container, so the outbound
/// watcher re-encodes it from scratch every poll. That re-encoding is not
/// byte-identical to Windows' own PNG encoder even for pixel-identical
/// images (different compression/filter choices) — comparing PNG bytes for
/// echo-detection therefore never matched, and every incoming image
/// immediately bounced straight back to Windows as if it were a fresh local
/// change. Comparing decoded pixels instead is encoder-independent and
/// fixes this.
fn decode_image(png_bytes: &[u8]) -> Option<Ready> {
    let rgba = match image::load_from_memory(png_bytes) {
        Ok(img) => img.to_rgba8(),
        Err(e) => {
            eprintln!("(clipboard: failed to decode incoming PNG, ignoring: {e})");
            return None;
        }
    };
    let (width, height) = (rgba.width() as usize, rgba.height() as usize);
    let raw = rgba.into_raw();
    let image = ImageData { width, height, bytes: raw.clone().into() };
    Some(Ready {
        content: Content::Image(width, height, raw),
        what: format!("a {}-byte image", png_bytes.len()),
        write: Box::new(move || Clipboard::new()?.set_image(image)),
    })
}

/// Reads the local clipboard's current image, if any, as decoded RGBA
/// pixels — the comparison unit for change/echo detection (see
/// `decode_image`'s doc comment for why PNG bytes don't
/// work for this). Encoded to PNG only once actually decided to send, in
/// `run_clipboard_watcher`.
fn read_local_clipboard_image_rgba() -> Option<(usize, usize, Vec<u8>)> {
    let image_data = Clipboard::new().ok()?.get_image().ok()?;
    Some((image_data.width, image_data.height, image_data.bytes.into_owned()))
}

fn encode_png(width: usize, height: usize, rgba: &[u8]) -> Option<Vec<u8>> {
    let mut png_bytes = Vec::new();
    PngEncoder::new(&mut png_bytes).write_image(rgba, width as u32, height as u32, ExtendedColorType::Rgba8).ok()?;
    Some(png_bytes)
}

/// Downscales an image until its PNG encoding fits the small path, for
/// images whose full-resolution PNG doesn't: the preview sent at once
/// while the full-size image goes over the big path (Windows fetches it by
/// asking us to push it, `ClipboardAsk`). First guess assumes PNG size
/// scales with pixel count; each retry shrinks a further 20%. `None` if
/// even that fails.
fn shrink_png_to_fit(width: usize, height: usize, rgba: &[u8], full_png_len: usize) -> Option<Vec<u8>> {
    use image::{imageops, RgbaImage};
    let full = RgbaImage::from_raw(width as u32, height as u32, rgba.to_vec())?;
    let mut scale = ((MAX_SMALL_PATH_SIZE as f64 / full_png_len as f64).sqrt() * 0.95).min(0.95);
    for _ in 0..8 {
        let w = ((width as f64 * scale).round() as u32).max(1);
        let h = ((height as f64 * scale).round() as u32).max(1);
        let resized = imageops::resize(&full, w, h, imageops::FilterType::Triangle);
        let png = encode_png(w as usize, h as usize, resized.as_raw())?;
        if png.len() < MAX_SMALL_PATH_SIZE {
            println!("(clipboard: image too big for the small path ({full_png_len} bytes at {width}x{height}), sending it downscaled to {w}x{h}, {} bytes)", png.len());
            return Some(png);
        }
        scale *= 0.8;
    }
    None
}

/// Writes a full-size clipboard image for Windows to fetch, under a new
/// name each time: an earlier one may still be about to be sent (a push
/// that finds it superseded stops on its own, see CLIPBOARD_GENERATION).
/// Ones older than an hour are deleted, long after any push of them.
fn write_outbound_image(png: &[u8]) -> std::io::Result<PathBuf> {
    let dir = cache_dir().join("outbound-images");
    std::fs::create_dir_all(&dir)?;
    crate::drag_in::prune_old_drags(&dir, Duration::from_secs(3600));
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
    let path = dir.join(format!("{stamp}.png"));
    std::fs::write(&path, png)?;
    Ok(path)
}

/// macOS -> Windows clipboard sync: polls the pasteboard's change count (there
/// is no "notify me on change") and forwards every new copy into `clip_tx`.
/// Files come first, then text, then an image, the order real MWB uses (see
/// `text_wins_over_image` for the one exception).
pub fn run_clipboard_watcher(clip_tx: Sender<LocalCopy>, shared: ClipboardShared) {
    let mut last_change = pasteboard_change_count();
    let _ = WATCHED.set(shared.clone());
    let mut stretch = sync_stretch();
    loop {
        std::thread::sleep(Duration::from_millis(500));
        // Not looked at while paused, and what was copied until syncing was
        // resumed isn't sent after that either.
        let Some(current) = sync_stretch() else {
            stretch = None;
            continue;
        };
        if stretch != Some(current) {
            stretch = Some(current);
            last_change = RESUMED_AT.load(Ordering::SeqCst);
        }
        // Nothing is read until the pasteboard has changed: reading an
        // image means fetching it as TIFF and converting it to RGBA, every
        // half second for as long as one sits on the clipboard otherwise. A
        // change only counts as handled once a read has found files, text
        // or an image in it: an app may clear the pasteboard and fill it a
        // moment later under the same count, and a read can fail, so until
        // then it's looked at again each time.
        let change = pasteboard_change_count();
        if change == last_change {
            continue;
        }
        let applied = shared.synced.lock().unwrap().applied();
        let Some(content) = read_local_clipboard(change) else { continue };
        let new = {
            let mut synced = shared.synced.lock().unwrap();
            // Something from Windows replaced it while it was being read:
            // look again.
            if synced.applied() != applied {
                continue;
            }
            synced.is_new(content.clone())
        };
        last_change = change;
        if new && let Some(event) = event_for(content) {
            let _ = clip_tx.send(LocalCopy { at: SystemTime::now(), stretch: current, event });
        }
    }
}

/// What's on the clipboard now that could go to Windows. `change` is the
/// pasteboard's change count it's expected to have.
fn read_local_clipboard(change: isize) -> Option<Content> {
    // A Finder file copy also puts the file's *icon* on the pasteboard as
    // TIFF (and its name as plain text): sending either would clobber
    // Windows' clipboard with a picture of a document icon or a bare file
    // name.
    let files = read_local_clipboard_files();
    if !files.is_empty() {
        return Some(Content::Files(files));
    }
    // Text first, as real MWB does, unless it's only a URL next to an image
    // (see `text_wins_over_image`). Reading the text is cheap; the image is
    // only read when it could be what's sent.
    let text = Clipboard::new().ok().and_then(|mut cb| cb.get_text().ok());
    if !text.as_deref().is_some_and(text_wins_over_image)
        && let Some((width, height, rgba)) = read_local_clipboard_image_rgba()
    {
        return Some(Content::Image(width, height, rgba));
    }
    read_formatting(text?, change).map(Content::Text)
}

/// `text`, just read from the clipboard, with its formatting. `None` if
/// something else (than `change`) has been copied meanwhile: the text may be
/// of either, so it's to be read again.
fn read_formatting(text: String, change: isize) -> Option<RichText> {
    if text.len() > MAX_TEXT_WITH_FORMATTING {
        return Some(RichText::plain(text));
    }
    let (html, rtf) = formatting_on(&NSPasteboard::generalPasteboard());
    (pasteboard_change_count() == change).then_some(RichText { text, html, rtf })
}

/// The HTML and RTF on a pasteboard, if any.
fn formatting_on(pasteboard: &NSPasteboard) -> (Option<String>, Option<String>) {
    objc2::rc::autoreleasepool(|_| {
        // SAFETY: AppKit's own constants.
        let (html, rtf) = unsafe { (NSPasteboardTypeHTML, NSPasteboardTypeRTF) };
        let html = pasteboard.stringForType(html).map(|html| html.to_string()).filter(|html| !html.trim().is_empty());
        // RTF is ASCII, but for a few apps that put bytes of some code page
        // in it: which one can't be told, so it isn't sent.
        let rtf = pasteboard.dataForType(rtf).and_then(|data| String::from_utf8(data.to_vec()).ok()).filter(|rtf| rtf.is_ascii() && !rtf.is_empty());
        (html, rtf)
    })
}

/// A new copy, as it goes to Windows.
fn event_for(content: Content) -> Option<ClipboardEvent> {
    match content {
        Content::Files(files) => Some(ClipboardEvent::Files(files)),
        // Encoded here, not on the input thread.
        Content::Text(rich) => {
            let encoded = rich.encode();
            Some(ClipboardEvent::Text { payload: encoded.payload, summary: encoded.summary })
        }
        Content::Image(width, height, rgba) => image_event(width, height, &rgba),
    }
}

/// An image as it goes to Windows: whole if its PNG fits the small path,
/// else a downscaled copy and the full-size PNG in a file.
fn image_event(width: usize, height: usize, rgba: &[u8]) -> Option<ClipboardEvent> {
    let png = encode_png(width, height, rgba)?;
    if png.len() < MAX_SMALL_PATH_SIZE {
        return Some(ClipboardEvent::Image(png));
    }
    let preview = shrink_png_to_fit(width, height, rgba, png.len());
    match write_outbound_image(&png) {
        Ok(path) => Some(ClipboardEvent::BigImage { preview, path }),
        Err(e) => {
            eprintln!("(clipboard: couldn't save the full-size image for Windows, sending only the downscaled one: {e})");
            preview.map(ClipboardEvent::Image)
        }
    }
}

/// The general pasteboard's change count, which goes up with every new
/// copy (ours included).
fn pasteboard_change_count() -> isize {
    objc2_app_kit::NSPasteboard::generalPasteboard().changeCount()
}

/// The files on the local clipboard (a Finder copy), if any.
fn read_local_clipboard_files() -> Vec<PathBuf> {
    Clipboard::new().ok().and_then(|mut cb| cb.get().file_list().ok()).unwrap_or_default()
}

/// Pulls whatever Windows announced for copy and paste and puts it on the
/// clipboard once fully received. Mirrors the Linux build's
/// `pull_file_from_windows`.
pub fn pull_from_windows(cfg: &Config, peer_addr: Option<SocketAddr>, shared: &ClipboardShared, arrival: Arrival) -> std::io::Result<()> {
    crate::drag_in::prune_old_drags(&received_copies_dir(), KEEP_COPIES);
    let mut pull = open_pull(cfg, peer_addr, POST_ACTION_OTHER)?;
    let (size, name) = (pull.size, pull.name.clone());

    if name == BIG_PATH_IMAGE_NAME || name == BIG_PATH_TEXT_NAME {
        let mut body = Vec::with_capacity(size);
        pull.read_body_into(&mut body)?;
        println!("[pull] Received big clipboard {name} ({size} bytes) from Windows.");
        arrival.put(shared, move || if name == BIG_PATH_IMAGE_NAME { decode_image(&body) } else { decode_text(&body) });
        return Ok(());
    }

    // A file goes straight to disk as it arrives, not through memory, into
    // a folder of its own: another pull of the same name may be going on.
    let mut dir = crate::drag_in::new_drag_dir(&received_copies_dir());
    dir.as_mut_os_string().push(format!("-{}", arrival.id));
    std::fs::create_dir_all(&dir)?;
    let dest = dir.join(safe_file_name(&name));
    let written = std::fs::File::create(&dest).and_then(|mut file| pull.read_body_into(&mut file));
    if let Err(e) = written {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(e);
    }
    put_files(arrival, vec![dest], shared);
    Ok(())
}

/// Puts received files on the clipboard, as a Finder copy of them would.
fn put_files(arrival: Arrival, paths: Vec<PathBuf>, shared: &ClipboardShared) {
    arrival.put(shared, move || {
        Some(Ready {
            content: Content::Files(paths.clone()),
            what: format!("{} copied file(s) or folder(s)", paths.len()),
            write: Box::new(move || Clipboard::new()?.set().file_list(&paths)),
        })
    });
}

/// Where files received from Windows get written before being placed on
/// the clipboard (as file URLs, same as a Finder copy, so pasting in Finder
/// copies them out of here), one folder per copy, deleted after a day.
fn received_copies_dir() -> PathBuf {
    cache_dir().join("received-files/copies")
}

const KEEP_COPIES: Duration = Duration::from_secs(24 * 3600);

/// Files copied on Windows, offered by the companion: fetches them all,
/// then puts them on the clipboard.
pub fn receive_companion_copy(link: &Arc<crate::companion::Link>, offer: mwb_protocol::companion::Offer, shared: &ClipboardShared) {
    let arrival = Arrival::begin();
    let link = link.clone();
    let shared = shared.clone();
    std::thread::spawn(move || {
        crate::drag_in::prune_old_drags(&received_copies_dir(), KEEP_COPIES);
        let _copy = link.track_copy(offer.id);
        if !arrival.still_synced() {
            return;
        }
        let dir = received_copies_dir().join(offer.id.to_string());
        match link.fetch_files(&offer, &dir, |_| {}) {
            Ok(paths) => put_files(arrival, paths, &shared),
            Err(e) => {
                eprintln!("[file-copy] Fetching files copied on Windows failed: {e}");
                if !mwb_protocol::companion::is_cancelled(&e) {
                    arrival.failed(&format!("Couldn't get the files copied there: {e}"));
                }
            }
        }
    });
}

/// Where a file dragged from Windows lands when it's let go before it could
/// be handed to an app: the Mac counterpart of where real MWB saves a drop
/// on Windows (`Desktop\MouseWithoutBorders\`). A later file with the same
/// name replaces the earlier one, as there.
pub fn dropped_files_dir() -> PathBuf {
    let home = std::env::var("HOME").expect("HOME not set");
    PathBuf::from(home).join("Desktop/MouseWithoutBorders")
}

/// Where files dragged from Windows are fetched to while being dragged
/// here, one folder per drag: the app they're dropped on reads them from
/// there, possibly a while later (a chat app uploading an attachment).
pub fn dragged_files_dir() -> PathBuf {
    cache_dir().join("dragged-files")
}

/// Fetches the file being dragged on Windows into `dir`, writing it to disk
/// as it arrives. `on_created` gets its path as soon as the (still empty)
/// file exists, so a drag of it can start while the rest downloads.
pub fn fetch_dragged_file(cfg: &Config, peer_addr: Option<SocketAddr>, dir: &std::path::Path, on_created: impl FnOnce(&std::path::Path)) -> std::io::Result<PathBuf> {
    let mut pull = open_pull(cfg, peer_addr, POST_ACTION_DESKTOP)?;
    std::fs::create_dir_all(dir)?;
    let dest = dir.join(safe_file_name(&pull.name));
    let mut file = std::fs::File::create(&dest)?;
    on_created(&dest);
    let result = pull.read_body_into(&mut file);
    if let Err(e) = result {
        // Not left half-written (a drag of it is cancelled on release).
        let _ = std::fs::remove_file(&dest);
        return Err(e);
    }
    Ok(dest)
}

/// Serves the pending big-path content to a peer that just connected to
/// our clipboard-server listener (port 15100) to pull it.
fn serve_pending(stream: TcpStream, cfg: &Config, pending: &Arc<Mutex<Option<Outbound>>>) -> std::io::Result<()> {
    big_path::serve(stream, cfg, || {
        let pending = pending.lock().unwrap();
        // A copy that a newer one has replaced isn't offered any more, nor
        // any while syncing is paused.
        let generation = PENDING_GENERATION.load(Ordering::SeqCst);
        let stale = generation != u64::MAX && (!sync_on() || superseded(Some(generation)));
        pending.as_ref().filter(|_| !stale).and_then(|o| outbound_items(o).into_iter().next())
    })
}

/// Answers Windows' ClipboardAsk: connects to *its* clipboard-server port
/// and pushes the pending big-path content (a dragged file, or a big
/// image). This is how Windows fetches anything big from this bridge: it
/// only pulls over a message connection it opened itself
/// (`IsConnectedByAClientSocketTo` in real MWB), and usually asks us to push
/// instead. `post_action` is echoed from the ask and
/// tells Windows what to do with the data (save a drop to its desktop, or
/// put it on the clipboard). Several dragged files go one per connection:
/// Windows takes one file per transfer, but accepts further pushes.
pub fn push_to_windows(cfg: &Config, peer_addr: Option<SocketAddr>, post_action: u32, shared: &ClipboardShared) -> std::io::Result<()> {
    let (outbound, pending_generation) = {
        let pending = shared.pending_outbound.lock().unwrap();
        (pending.clone(), PENDING_GENERATION.load(Ordering::SeqCst))
    };
    let Some(outbound) = outbound else {
        // Connecting with nothing to send would leave Windows saving an
        // empty file, so just don't answer.
        println!("[big-send] Windows asked for big-path data, but nothing is pending.");
        return Ok(());
    };
    // For the clipboard, only while nothing newer has been copied (see
    // CLIPBOARD_GENERATION); a drag's file goes regardless.
    let current = if post_action == POST_ACTION_OTHER {
        if !sync_on() || superseded(Some(pending_generation)) {
            println!("[big-send] Windows asked for clipboard data that a newer copy has replaced, or that was copied before a pause: not sending it.");
            return Ok(());
        }
        Some(pending_generation)
    } else {
        None
    };
    push_items(cfg, windows_clipboard_addr(cfg, peer_addr)?, post_action, &outbound_items(&outbound), current);
    Ok(())
}

// Every copy sent to Windows moves CLIPBOARD_GENERATION on.
// PENDING_GENERATION is the generation the pending big-path content was
// copied in (u64::MAX for a drag's files, which never go to the
// clipboard). Windows applies whichever transfer finishes, so a clipboard
// push that's still asked for or under way when something newer was
// copied would put the old content back over the new: it isn't sent, or
// is cut off before its last byte, which Windows discards.
static CLIPBOARD_GENERATION: AtomicU64 = AtomicU64::new(0);
static PENDING_GENERATION: AtomicU64 = AtomicU64::new(u64::MAX);

/// Something new was copied here and is being sent to Windows, so any
/// older clipboard content still waiting to be pushed is stale.
pub fn copied() {
    let copy = CLIPBOARD_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    crate::notify::copied(&crate::notify::TO_WINDOWS, copy);
}

/// The latest copy from Windows (see `Arrival`).
pub fn latest_arrival() -> u64 {
    LATEST_ARRIVAL.load(Ordering::SeqCst)
}

/// Which copy sent to Windows is the latest (see `copied`).
pub fn generation() -> u64 {
    CLIPBOARD_GENERATION.load(Ordering::SeqCst)
}

/// Copied content that goes the big path: pending until Windows asks.
pub fn set_pending_copy(shared: &ClipboardShared, outbound: Outbound) {
    let mut pending = shared.pending_outbound.lock().unwrap();
    *pending = Some(outbound);
    PENDING_GENERATION.store(CLIPBOARD_GENERATION.load(Ordering::SeqCst), Ordering::SeqCst);
}

/// A drag's files, pending until Windows asks for them on the drop.
pub fn set_pending_drag(shared: &ClipboardShared, outbound: Outbound) {
    let mut pending = shared.pending_outbound.lock().unwrap();
    *pending = Some(outbound);
    PENDING_GENERATION.store(u64::MAX, Ordering::SeqCst);
}

/// Whether clipboard content of `generation` has been replaced by a newer
/// copy (never, for `None`: a drag's files).
fn superseded(generation: Option<u64>) -> bool {
    generation.is_some_and(|g| CLIPBOARD_GENERATION.load(Ordering::SeqCst) != g)
}

/// Pushes `items` to Windows (see `big_path::push_all`) and tells the user
/// about those that failed. `current`: the clipboard generation they belong
/// to, if they're clipboard content (see CLIPBOARD_GENERATION).
fn push_items(cfg: &Config, addr: SocketAddr, post_action: u32, items: &[Item], current: Option<u64>) {
    let failed = big_path::push_all(cfg, addr, post_action, items, &|| !superseded(current));
    let Some((_, why)) = failed.last().filter(|_| !superseded(current)) else { return };
    let names: Vec<_> = failed
        .iter()
        .map(|((path, name), _)| if name == BIG_PATH_IMAGE_NAME { "the full-size image".into() } else { path.file_name().unwrap_or_default().to_string_lossy() })
        .collect();
    let body = format!("Couldn't send {}: {why}", crate::notify::names(&names));
    match current {
        Some(copy) => crate::notify::copy_problem(&crate::notify::TO_WINDOWS, copy, "Copy to Windows failed", &body),
        None => crate::notify::problem("Drag to Windows failed", &body),
    }
}

/// Listens on the clipboard-server port for Windows connecting in to pull
/// pending big-path content. Mirrors the Linux build's
/// `run_file_server_listener`.
pub fn run_file_server_listener(active: Arc<Mutex<Config>>, pending: Arc<Mutex<Option<Outbound>>>) {
    let listener = match TcpListener::bind(("0.0.0.0", FILE_LISTEN_PORT)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[image-serve] Failed to bind :{FILE_LISTEN_PORT}: {e}");
            return;
        }
    };
    println!("[image-serve] Listening on :{FILE_LISTEN_PORT} for big-path image pulls.");

    for conn in listener.incoming() {
        match conn {
            Ok(stream) => {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(300)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(300)));
                // The PC we're currently connected to (its security key).
                let cfg = active.lock().unwrap().clone();
                let pending = pending.clone();
                std::thread::spawn(move || {
                    if let Err(e) = serve_pending(stream, &cfg, &pending) {
                        eprintln!("[image-serve] Session ended: {e}");
                    }
                });
            }
            Err(e) => eprintln!("[image-serve] Accept error: {e}"),
        }
    }
}

/// Exposes the shared pending-outbound slot to `main.rs`'s receive loop
/// (set when a `BigImage` event arrives or a file is dragged out) and the
/// file-server listener (read when Windows connects to pull it).
pub fn pending_outbound(shared: &ClipboardShared) -> Arc<Mutex<Option<Outbound>>> {
    shared.pending_outbound.clone()
}

pub fn peer_machine_id(shared: &ClipboardShared) -> Option<u32> {
    *shared.peer_machine_id.lock().unwrap()
}


#[cfg(test)]
mod generation_tests {
    use super::*;

    #[test]
    fn a_newer_copy_makes_a_clipboard_push_stale() {
        let generation = CLIPBOARD_GENERATION.load(Ordering::SeqCst);
        assert!(!superseded(Some(generation)));
        copied();
        assert!(superseded(Some(generation)));
        // A drag's file (no generation) goes regardless.
        assert!(!superseded(None));
    }
}

#[cfg(test)]
mod watcher_tests {
    use super::*;

    fn files(names: &[&str]) -> Content {
        Content::Files(names.iter().map(PathBuf::from).collect())
    }

    fn from_windows(content: Content) -> Synced<Content> {
        let mut synced = Synced::new(None);
        synced.apply(content, || Ok::<_, ()>(())).unwrap();
        synced
    }

    #[test]
    fn a_copy_made_here_is_sent_and_what_came_from_windows_is_not() {
        let mut synced = from_windows(files(&["/cache/a.txt"]));
        assert!(!synced.is_new(files(&["/cache/a.txt"])));
        assert!(synced.is_new(files(&["/b.txt"])));
        assert!(synced.is_new(Content::Text(RichText::plain("hi"))));
        // Copied here again, after something else: a new copy, though it
        // once came from Windows.
        assert!(synced.is_new(files(&["/cache/a.txt"])));
    }

    #[test]
    fn an_image_from_windows_is_told_by_its_pixels() {
        let pixels = |v: u8| Content::Image(2, 2, vec![v; 16]);
        let mut synced = from_windows(pixels(1));
        assert!(!synced.is_new(pixels(1)));
        assert!(synced.is_new(pixels(2)));
        assert!(matches!(event_for(pixels(2)), Some(ClipboardEvent::Image(_))));
    }

    #[test]
    fn formatted_text_goes_on_the_pasteboard_and_back() {
        // One of its own, not the user's clipboard.
        let pasteboard = NSPasteboard::pasteboardWithUniqueName();
        let copied = RichText { text: "Živjo".into(), html: Some("<b>Živjo</b>".into()), rtf: Some("{\\rtf1 \\b \\u381?ivjo}".into()) };
        write_text(&pasteboard, &copied).unwrap();
        let text = pasteboard.stringForType(unsafe { NSPasteboardTypeString }).unwrap().to_string();
        let (html, rtf) = formatting_on(&pasteboard);
        assert_eq!(RichText { text, html, rtf }, copied);
        write_text(&pasteboard, &RichText::plain("plain")).unwrap();
        assert_eq!(formatting_on(&pasteboard), (None, None));
        // SAFETY: a plain method without arguments, missing from the bindings.
        let () = unsafe { objc2::msg_send![&*pasteboard, releaseGlobally] };
    }

    #[test]
    fn accented_file_names_are_the_same_however_they_are_written() {
        let mut synced = from_windows(files(&["/cache/poro\u{10d}ilo.txt"]));
        assert!(!synced.is_new(files(&["/cache/poroc\u{30c}ilo.txt"])));
        assert!(synced.is_new(files(&["/cache/porocilo.txt"])));
    }

    #[test]
    fn only_the_latest_arrival_goes_on_the_clipboard() {
        // With a made-up change count; the real clipboard isn't touched.
        let count = std::cell::Cell::new(7);
        let begin = || Arrival { id: LATEST_ARRIVAL.fetch_add(1, Ordering::SeqCst) + 1, pasteboard: count.get(), stretch: Some(0) };
        let write = || count.set(count.get() + 1);
        let mut writes = OwnWrites::default();

        let (older, newer) = (begin(), begin());
        assert!(!writes.put(older, || count.get(), || panic!("a newer one is on its way")));
        assert!(writes.put(newer, || count.get(), write));

        // One that began before our own write of another still goes on.
        let first = begin();
        assert!(writes.put(first, || count.get(), write));
        let second = Arrival { pasteboard: first.pasteboard, ..begin() };
        assert!(writes.put(second, || count.get(), write));

        // But not over something copied here since.
        let stale = begin();
        write();
        assert!(!writes.put(stale, || count.get(), || panic!("something was copied here since")));
    }
}
