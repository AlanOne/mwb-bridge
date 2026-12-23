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

use std::io::Read;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use arboard::{Clipboard, ImageData};
use flate2::read::DeflateDecoder;
use image::ExtendedColorType;
use image::codecs::png::PngEncoder;
use image::ImageEncoder;
use mwb_protocol::channel::{Channel, Purpose, Role};
use mwb_protocol::clipboard_sync::Synced;
use mwb_protocol::config::Config;
use mwb_protocol::mwb_protocol::*;

// The separate "clipboard server" port (BASE_PORT) that big-path bytes
// travel over — a distinct TCP connection from the message server, opened
// on demand in whichever direction a big-path transfer is actually
// happening. Same port Linux's daemon.rs uses.
pub const FILE_LISTEN_PORT: u16 = 15100;

/// Something copied here, and when, so it isn't sent long after.
pub struct LocalCopy {
    pub at: SystemTime,
    /// The stretch of syncing it was made in (see `sync_stretch`).
    pub stretch: u64,
    pub event: ClipboardEvent,
}

pub enum ClipboardEvent {
    Text(String),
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

/// One file of pending content, and the name its header carries.
type Item = (PathBuf, String);

/// What `outbound` sends, one item per transfer. A file goes by its base
/// name, the only part of the header's name Windows keeps, behind a `/`
/// (see `file_header_name`).
fn outbound_items(outbound: &Outbound) -> Vec<Item> {
    match outbound {
        Outbound::Image(path) => vec![(path.clone(), BIG_PATH_IMAGE_NAME.to_string())],
        Outbound::Files(paths) => paths
            .iter()
            .map(|p| (p.clone(), file_header_name(&p.file_name().map_or_else(|| "file".to_string(), |n| n.to_string_lossy().into_owned()))))
            .collect(),
    }
}

/// What a clipboard change left on the clipboard, as the watcher reads it.
#[derive(Clone)]
enum Content {
    Text(String),
    /// Width, height and decoded RGBA pixels, *not* PNG container bytes: see
    /// `decode_image`'s doc comment for why the comparison
    /// has to happen on pixels.
    Image(usize, usize, Vec<u8>),
    Files(Vec<PathBuf>),
}

impl PartialEq for Content {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Text(a), Self::Text(b)) => a == b,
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
    fn apply(&self, ready: Ready) {
        match self.synced.lock().unwrap().apply(ready.content, ready.write) {
            Ok(()) => println!("(clipboard: {} from Windows is on the clipboard)", ready.what),
            Err(e) => {
                eprintln!("(clipboard: couldn't put {} from Windows on the clipboard: {e})", ready.what);
                crate::notify::problem("Copy from Windows failed", &format!("Couldn't put it on the clipboard: {e}"));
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
                        let Some(ready) = decode() else { return };
                        let what = ready.what.clone();
                        if !arrival.still_synced() {
                            println!("(clipboard: syncing was paused, not putting {what} from Windows on the clipboard)");
                            return;
                        }
                        if !writes.put(arrival, pasteboard_change_count, || shared.apply(ready)) {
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

/// Decodes text as Windows sends it: raw-DEFLATE-inflate, UTF-16LE-decode,
/// strip the `"TXT" + text + SEP` wrapper, see PROTOCOL.md's clipboard
/// section.
fn decode_text(compressed: &[u8]) -> Option<Ready> {
    let mut inflated = Vec::new();
    if let Err(e) = DeflateDecoder::new(compressed).read_to_end(&mut inflated) {
        eprintln!("(clipboard: failed to inflate incoming text, ignoring: {e})");
        return None;
    }
    let utf16: Vec<u16> = inflated.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect();
    let decoded = String::from_utf16_lossy(&utf16);

    let Some(text) = decoded.split(CLIPBOARD_SEP).find_map(|frag| frag.strip_prefix("TXT")) else {
        // Some Windows copies (seen live from a browser, 2026-09-29) arrive
        // as an `HTM` fragment only — CF_HTML, no plain-text fragment at
        // all. Apply those as HTML plus a tag-stripped plain-text
        // alternative, so both rich and plain paste targets get something.
        if let Some(cf_html) = decoded.split(CLIPBOARD_SEP).find_map(|frag| frag.strip_prefix("HTM")) {
            return Some(decode_html(cf_html));
        }
        let shape: Vec<String> = decoded
            .split(CLIPBOARD_SEP)
            .map(|f| {
                let head: Vec<String> = f.chars().take(4).map(|c| format!("{:04x}", c as u32)).collect();
                format!("[len={} head={}]", f.chars().count(), head.join(" "))
            })
            .collect();
        // Shape only (tag + length per fragment, first chars' code points),
        // never the clipboard content itself.
        eprintln!("(clipboard: no TXT or HTM fragment in incoming data, ignoring: inflated={}B fragments={})", inflated.len(), shape.join(" "));
        return None;
    };

    let text = text.to_string();
    Some(Ready {
        content: Content::Text(text.clone()),
        what: format!("{} chars of text", text.chars().count()),
        write: Box::new(move || Clipboard::new()?.set_text(text)),
    })
}

/// Decodes a CF_HTML payload (`Version:...` header lines, then the HTML
/// document with the copied part between `<!--StartFragment-->` and
/// `<!--EndFragment-->`). The header's StartFragment/EndFragment byte
/// offsets aren't used — they count UTF-8 bytes of Windows' original
/// buffer, which doesn't survive MWB's UTF-16 round trip reliably; the
/// comment markers are part of the CF_HTML spec and always present.
fn decode_html(cf_html: &str) -> Ready {
    let fragment = match (cf_html.find("<!--StartFragment-->"), cf_html.find("<!--EndFragment-->")) {
        (Some(a), Some(b)) if a < b => &cf_html[a + "<!--StartFragment-->".len()..b],
        _ => cf_html.find('<').map_or(cf_html, |i| &cf_html[i..]),
    };
    let plain = html_to_plain_text(fragment);
    let html = fragment.to_string();
    Ready {
        // The watcher sees the plain-text alternative via get_text(), so
        // that's what mustn't be bounced back to Windows as new.
        content: Content::Text(plain.clone()),
        what: format!("{} chars of HTML ({} as plain text)", html.chars().count(), plain.chars().count()),
        write: Box::new(move || Clipboard::new()?.set_html(html, Some(plain))),
    }
}

/// Crude but adequate HTML-to-text for the plain-text alternative: block
/// ends become newlines, tags are dropped, the common entities decoded,
/// runs of blank lines collapsed. Not a real HTML parser — rich targets get
/// the actual HTML anyway; this only needs to be sensible in a plain one.
fn html_to_plain_text(html: &str) -> String {
    let mut out = String::new();
    let mut rest = html;
    while let Some(lt) = rest.find('<') {
        out.push_str(&rest[..lt]);
        let Some(gt) = rest[lt..].find('>') else {
            rest = "";
            break;
        };
        let tag = rest[lt + 1..lt + gt].trim_start_matches('/').to_ascii_lowercase();
        let name = tag.split(|c: char| c.is_whitespace() || c == '/').next().unwrap_or("");
        let is_block = matches!(name, "br" | "p" | "div" | "li" | "tr" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6");
        if is_block && !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        rest = &rest[lt + gt + 1..];
    }
    out.push_str(rest);
    let decoded = out
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&");
    let mut lines: Vec<&str> = Vec::new();
    for line in decoded.lines().map(str::trim) {
        if !(line.is_empty() && lines.last().is_none_or(|l| l.is_empty())) {
            lines.push(line);
        }
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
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
        let Some(content) = read_local_clipboard() else { continue };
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

/// What's on the clipboard now that could go to Windows.
fn read_local_clipboard() -> Option<Content> {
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
    text.map(Content::Text)
}

/// A new copy, as it goes to Windows.
fn event_for(content: Content) -> Option<ClipboardEvent> {
    match content {
        Content::Files(files) => Some(ClipboardEvent::Files(files)),
        Content::Text(text) => Some(ClipboardEvent::Text(text)),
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

/// Returns `addr` with its port changed, preserving an IPv6 address's scope
/// ID/flow info if present — see the Linux build's identical helper for why
/// this matters (a plain `SocketAddr::new` silently drops a link-local
/// IPv6 address's scope ID, breaking the connection).
fn with_port(addr: SocketAddr, port: u16) -> SocketAddr {
    match addr {
        SocketAddr::V4(v4) => SocketAddr::new((*v4.ip()).into(), port),
        SocketAddr::V6(v6) => SocketAddr::V6(std::net::SocketAddrV6::new(*v6.ip(), port, v6.flowinfo(), v6.scope_id())),
    }
}

/// Opens a connection to Windows' clipboard-server socket (port 15100), at
/// the address the live message connection already uses (see PROTOCOL.md
/// on why not to resolve the hostname again).
fn connect_to_windows_clipboard_port(cfg: &Config, peer_addr: Option<SocketAddr>) -> std::io::Result<TcpStream> {
    connect_clipboard(windows_clipboard_addr(cfg, peer_addr)?)
}

fn windows_clipboard_addr(cfg: &Config, peer_addr: Option<SocketAddr>) -> std::io::Result<SocketAddr> {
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
    let stream = TcpStream::connect(addr)?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(300)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(300)));
    Ok(stream)
}

/// A pull from Windows' clipboard-server socket with the header read, ready
/// for its body.
struct Pull {
    stream: TcpStream,
    channel: Channel,
    size: usize,
    name: String,
}

impl Pull {
    fn read_body_into(&mut self, out: &mut impl std::io::Write) -> std::io::Result<()> {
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
fn open_pull(cfg: &Config, peer_addr: Option<SocketAddr>, post_action: u32) -> std::io::Result<Pull> {
    let mut stream = connect_to_windows_clipboard_port(cfg, peer_addr)?;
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

/// The header's `name` is a full Windows path (`C:\Users\...\file.txt`) —
/// `Path::file_name` only splits on `/` here, so split on both manually
/// (the Linux build hit this live: a file landed named with the literal
/// full path). Also refuses `.`/`..`/empty, which would otherwise make
/// `dir.join` resolve outside the received-files directory.
pub(crate) fn safe_file_name(windows_path: &str) -> String {
    let base = windows_path.rsplit(['/', '\\']).next().unwrap_or(windows_path).trim();
    match base {
        "" | "." | ".." => "received-file".to_string(),
        _ => base.to_string(),
    }
}

/// Sends one item as the 1024-byte header plus body, over a clipboard-
/// server connection whose handshake is done.
/// With `current` set, it stops (an error, the connection then dropped)
/// once the clipboard moves past that generation.
fn send_item(out: &mut impl std::io::Write, channel: &mut Channel, (path, name): &Item, current: Option<u64>) -> std::io::Result<()> {
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len() as usize;
    // Not even the header for content that's already stale.
    if superseded(current) {
        return Err(superseded_error());
    }
    let header = build_file_header(size, name);
    channel.send(out, &header)?;
    channel.send_body(out, &mut std::io::BufReader::new(&mut file), size)?;
    println!("[big-send] Sent {name:?} ({size} bytes) to Windows.");
    Ok(())
}

/// Serves the pending big-path content to a peer that just connected to
/// our clipboard-server listener (port 15100) to pull it — mirrors the
/// Linux build's `serve_file_to_peer`.
fn serve_pending(mut stream: TcpStream, cfg: &Config, pending: &Arc<Mutex<Option<Outbound>>>) -> std::io::Result<()> {
    let mut channel = Channel::open(&mut stream, &cfg.security_key, Role::Server, Purpose::Clipboard)?;

    // Answering a pull, v0.103+ only takes a Clipboard, as real MWB answers
    // on every version. v0.102 got ClipboardPush from here all along.
    let answer = if channel.peer_is_proven() { PACKAGE_TYPE_CLIPBOARD } else { PACKAGE_TYPE_CLIPBOARD_PUSH };
    let hs = build_clipboard_handshake(answer, cfg.machine_id, &cfg.machine_name);
    channel.clipboard_handshake(&mut stream, &hs, true)?;

    // A pull carries one file, so only the first of several. Windows
    // usually asks for a push instead (see push_to_windows); it only pulls
    // over a message connection it opened itself.
    let first = {
        let pending = pending.lock().unwrap();
        // A copy that a newer one has replaced isn't offered any more, nor
        // any while syncing is paused.
        let generation = PENDING_GENERATION.load(Ordering::SeqCst);
        let stale = generation != u64::MAX && (!sync_on() || superseded(Some(generation)));
        pending.as_ref().filter(|_| !stale).and_then(|o| outbound_items(o).into_iter().next())
    };
    let Some(item) = first else {
        let header = build_file_header(0, "Nothing currently available");
        channel.send(&mut stream, &header)?;
        return Ok(());
    };
    send_item(&mut stream, &mut channel, &item, None)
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

fn superseded_error() -> std::io::Error {
    std::io::Error::other("a newer copy replaced it")
}

/// Writes to `inner` in pieces of at most 64KB, failing before any piece
/// once the clipboard has moved past `generation`: so a push of stale
/// content stops within one piece, even when the last of it was already
/// read from disk.
struct WhileCurrent<W> {
    inner: W,
    generation: Option<u64>,
}

impl<W: std::io::Write> std::io::Write for WhileCurrent<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if superseded(self.generation) {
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

/// Pushes each item over its own connection to `addr`, strictly one after
/// another: Windows handles one transfer at a time and refuses a new one
/// that waits more than 3s for the last (Clipboard.cs's
/// ExecuteClipboardReceive). A failed item is logged and skipped.
/// `current`: the clipboard generation these items belong to, if they're
/// clipboard content (see CLIPBOARD_GENERATION).
fn push_items(cfg: &Config, addr: SocketAddr, post_action: u32, items: &[Item], current: Option<u64>) {
    let mut failed = Vec::new();
    let mut why = String::new();
    for (i, item) in items.iter().enumerate() {
        if let Err(e) = push_item(cfg, addr, post_action, item, current) {
            eprintln!("[big-send] Sending {:?} ({} of {}) failed: {e}", item.1, i + 1, items.len());
            let name = item.0.file_name().unwrap_or_default().to_string_lossy();
            failed.push(if item.1 == BIG_PATH_IMAGE_NAME { "the full-size image".into() } else { name });
            why = e.to_string();
        }
    }
    if failed.is_empty() || superseded(current) {
        return;
    }
    let body = format!("Couldn't send {}: {why}", crate::notify::names(&failed));
    match current {
        Some(copy) => crate::notify::copy_problem(&crate::notify::TO_WINDOWS, copy, "Copy to Windows failed", &body),
        None => crate::notify::problem("Drag to Windows failed", &body),
    }
}

fn push_item(cfg: &Config, addr: SocketAddr, post_action: u32, item: &Item, current: Option<u64>) -> std::io::Result<()> {
    let mut stream = connect_clipboard(addr)?;
    let mut channel = Channel::open(&mut stream, &cfg.security_key, Role::Client, Purpose::Clipboard)?;

    let hs = build_clipboard_handshake_with_action(PACKAGE_TYPE_CLIPBOARD_PUSH, post_action, cfg.machine_id, &cfg.machine_name);
    channel.clipboard_handshake(&mut stream, &hs, true)?;

    let sent = send_item(&mut WhileCurrent { inner: &mut stream, generation: current }, &mut channel, item, current);
    // Superseded while (or just after) sending: reset rather than close, so
    // Windows doesn't apply it, or toast about a short one.
    if superseded(current) {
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
mod push_tests {
    use super::*;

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
            push_items(&cfg, addr, POST_ACTION_DESKTOP, &outbound_items(&Outbound::Files(vec![a.clone(), b.clone()])), None);

            let received = windows.join().unwrap();
            assert_eq!(received, vec![
                ("/image001.txt".to_string(), b"first file".to_vec(), POST_ACTION_DESKTOP),
                ("/two.bin".to_string(), vec![7u8; 64], POST_ACTION_DESKTOP),
            ]);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod generation_tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn a_clipboard_push_stops_once_something_newer_is_copied() {
        let generation = CLIPBOARD_GENERATION.load(Ordering::SeqCst);
        let mut sink = Vec::new();
        let mut out = WhileCurrent { inner: &mut sink, generation: Some(generation) };
        out.write_all(&[1u8; 100_000]).unwrap();
        copied();
        assert!(out.write(&[1u8]).is_err());
        assert!(superseded(Some(generation)));
        assert_eq!(sink.len(), 100_000);
        // A drag's file (no generation) goes regardless.
        let mut drag = WhileCurrent { inner: Vec::new(), generation: None };
        assert_eq!(drag.write(&[1u8]).unwrap(), 1);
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
        assert!(synced.is_new(Content::Text("hi".into())));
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
    fn windows_reasons_for_sending_nothing_are_readable() {
        assert_eq!(refusal(r"C:\Users\a\My - Stuff - Folder is not supported, zip it first!"), "My - Stuff: Folder is not supported, zip it first");
        assert_eq!(refusal(r"C:\Users\a\gone.txt not found!"), "gone.txt not found");
        assert_eq!(refusal(r"C:\Users\a\none.txt"), "none.txt is empty");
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
