// Mac -> Windows file drag: telling whether a Finder (or any app's) file
// drag is in progress when the cursor leaves for Windows.
//
// Real MWB finds this out on Windows with a hidden helper window placed
// under the cursor to catch the drag's DragEnter. macOS needs no trick:
// every drag writes what's being dragged to the shared drag pasteboard
// (NSPasteboardNameDrag) when it starts. Its contents outlive the drag, so
// a drag counts as current only if the pasteboard changed after the left
// button went down.

use std::path::{Path, PathBuf};

use mwb_protocol::mwb_protocol::MAX_CLIPBOARD_FILE_SIZE;
use objc2::rc::autoreleasepool;
use objc2_app_kit::{NSPasteboard, NSPasteboardNameDrag, NSPasteboardTypeFileURL};
use objc2_foundation::{NSString, NSURL};

pub struct DragOut {
    // The drag pasteboard's changeCount when the left button went down.
    baseline: Option<isize>,
}

impl DragOut {
    pub fn new() -> Self {
        Self { baseline: None }
    }

    /// Call when Windows forwards a left-button press.
    pub fn mouse_down(&mut self) {
        self.baseline = Some(drag_pasteboard_change_count());
    }

    /// The files being dragged right now, if a drag with files on it
    /// started since the last `mouse_down`; empty otherwise.
    pub fn dragged_files(&self) -> Vec<PathBuf> {
        let Some(baseline) = self.baseline else { return Vec::new() };
        if drag_pasteboard_change_count() == baseline {
            return Vec::new();
        }
        drag_pasteboard_files()
    }
}

impl Default for DragOut {
    fn default() -> Self {
        Self::new()
    }
}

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

fn drag_pasteboard() -> objc2::rc::Retained<NSPasteboard> {
    NSPasteboard::pasteboardWithName(unsafe { NSPasteboardNameDrag })
}

fn drag_pasteboard_change_count() -> isize {
    autoreleasepool(|_| drag_pasteboard().changeCount())
}

fn drag_pasteboard_files() -> Vec<PathBuf> {
    autoreleasepool(|_| {
        let Some(items) = drag_pasteboard().pasteboardItems() else { return Vec::new() };
        items
            .iter()
            .filter_map(|item| item.stringForType(unsafe { NSPasteboardTypeFileURL }))
            .filter_map(|url| file_url_path(&url))
            .collect()
    })
}

/// A `file://` URL string (percent-encoded, possibly a file reference URL
/// like `file:///.file/id=...`) as a plain path.
fn file_url_path(url: &NSString) -> Option<PathBuf> {
    let url = NSURL::URLWithString(url)?;
    // Resolves file reference URLs to a path URL; a path URL comes back as is.
    let url = url.filePathURL().unwrap_or(url);
    url.path().map(|p| PathBuf::from(p.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn file_urls_decode_to_paths() {
        let url = NSString::from_str("file:///Users/someone/My%20File.txt");
        assert_eq!(file_url_path(&url), Some(PathBuf::from("/Users/someone/My File.txt")));
    }
}
