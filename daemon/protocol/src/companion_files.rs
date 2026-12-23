// Both bridges' side of file transfers with the Windows companion: offers,
// data connections, and rebuilding an offer's folders on disk. The control
// connection is each bridge's own. See `companion` for the protocol.

use std::collections::{HashMap, HashSet};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::big_path::{fit_name, safe_file_name};
use crate::companion::{self as proto, FileInfo, FrameReader, FrameWriter, Hello, Offer, Transfers};
use crate::config::Config;

/// What two paths have in common if the disk takes them for the same file
/// (macOS ignores case, Linux doesn't).
pub type SameName = fn(&Path) -> String;

/// An offer's file names for the log, the first 20 of them.
pub fn name_list(offer: &Offer) -> String {
    let names: Vec<&str> = offer.files.iter().take(20).map(|f| f.name.as_str()).collect();
    format!("{}{}", names.join(", "), if offer.files.len() > 20 { ", ..." } else { "" })
}

/// The offer of `files`, as `companion::expand_offer_paths` gives them.
pub fn offer_of(id: u64, files: &[(PathBuf, String)]) -> Offer {
    let size = |p: &PathBuf| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    Offer { id, files: files.iter().map(|(p, name)| FileInfo { name: name.clone(), size: size(p) }).collect() }
}

/// A fresh offer id: unique even for offers made in the same millisecond
/// (a copy and a drag at once), and above any from an earlier run, which
/// the companion may still have (they're milliseconds since 1970).
pub fn next_offer_id() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
    let mut last = LAST.load(Ordering::SeqCst);
    loop {
        let id = now.max(last + 1);
        match LAST.compare_exchange(last, id, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return id,
            Err(actual) => last = actual,
        }
    }
}

fn data_connection(addr: SocketAddr, cfg: &Config, op: &str, id: u64) -> std::io::Result<(FrameWriter<TcpStream>, FrameReader<TcpStream>)> {
    let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));
    let read_half = stream.try_clone()?;
    let (mut writer, reader) = proto::open(stream, read_half, &cfg.security_key)?;
    writer.write_json(proto::HELLO, &Hello::data(&cfg.machine_name, op, id))?;
    Ok((writer, reader))
}

/// Creates the offer's files, empty, in `dir`, rebuilding folders from
/// their relative names (`folder/sub/a.txt`), each part made safe. Every
/// offered folder keeps one place, and any name that would land on
/// something already there (a file where a folder goes, or a name the disk
/// takes for the same) gets " (2)" and so on. Each
/// loose file is a top-level item of its own. Returns every file in offer
/// order, and the top-level items, each passed to `on_created` once
/// everything exists. On failure, everything made in `dir` is removed.
fn create_placeholders(offer: &Offer, dir: &Path, same_name: SameName, mut on_created: impl FnMut(&Path)) -> std::io::Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    std::fs::create_dir_all(dir)?;
    let laid_out = lay_out(offer, dir, same_name).and_then(|(files, top)| {
        for path in &files {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::File::create(path)?;
        }
        Ok((files, top))
    });
    match laid_out {
        Ok((files, top)) => {
            for path in &top {
                on_created(path);
            }
            Ok((files, top))
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(dir);
            Err(e)
        }
    }
}

/// Where each of the offer's files goes under `dir`, and the top-level
/// items (see `create_placeholders`).
fn lay_out(offer: &Offer, dir: &Path, same_name: SameName) -> std::io::Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    // Keyed by `same_name`, as the disk compares names.
    let mut taken: HashSet<String> = HashSet::new();
    // Offered folder path (as sent) -> where it was rebuilt.
    let mut folders: HashMap<String, PathBuf> = HashMap::new();
    let mut files = Vec::new();
    let mut top = Vec::new();
    for file in &offer.files {
        let parts = proto::name_parts(&file.name);
        let mut parent = dir.to_path_buf();
        let mut raw_prefix = String::new();
        for (i, part) in parts[..parts.len() - 1].iter().enumerate() {
            raw_prefix.push('/');
            raw_prefix.push_str(part);
            let folder = match folders.get(&raw_prefix) {
                Some(folder) => folder.clone(),
                None => {
                    let folder = claim(&parent, &safe_file_name(part), &mut taken, same_name);
                    folders.insert(raw_prefix.clone(), folder.clone());
                    if i == 0 {
                        top.push(folder.clone());
                    }
                    folder
                }
            };
            parent = folder;
        }
        let path = claim(&parent, &safe_file_name(parts[parts.len() - 1]), &mut taken, same_name);
        if parts.len() == 1 {
            top.push(path.clone());
        }
        files.push(path);
    }
    Ok((files, top))
}

/// `parent/name`, or `parent/stem (2).ext` and so on, whichever nothing in
/// `taken` has yet (as the disk compares names); then it has.
fn claim(parent: &Path, name: &str, taken: &mut HashSet<String>, same_name: SameName) -> PathBuf {
    let mut path = parent.join(name);
    let mut n = 2;
    while !taken.insert(same_name(&path)) {
        path = parent.join(fit_name(name, &format!(" ({n})")));
        n += 1;
    }
    path
}

/// Fills the files at `paths` from `reader`.
fn receive_into(reader: &mut FrameReader<TcpStream>, paths: Vec<PathBuf>, progress: impl FnMut(u64)) -> std::io::Result<Vec<PathBuf>> {
    proto::receive_files(
        reader,
        |h| paths.get(h.index as usize).cloned().ok_or_else(|| std::io::Error::other(format!("file {} isn't in the offer", h.index))),
        progress,
    )
}

/// Fetches an offer's files into `dir`. Every file is created (empty) up
/// front, before connecting, and passed to `on_created`, so a drag of them
/// all can start while the bytes are still arriving. If fetching fails, the
/// files are deleted again (a drag already using them is cancelled on
/// release, since its fetch failed). Returns (and passes to `on_created`)
/// the offer's top-level items: its files, and the folders files inside
/// folders were rebuilt in.
pub fn fetch_files(
    transfers: &Transfers,
    companion: std::io::Result<SocketAddr>,
    cfg: &Config,
    offer: &Offer,
    dir: &Path,
    same_name: SameName,
    on_created: impl FnMut(&Path),
) -> std::io::Result<Vec<PathBuf>> {
    let (files, top) = create_placeholders(offer, dir, same_name, on_created)?;
    let total = offer.files.iter().map(|f| f.size).sum();
    let result = match transfers.begin(offer.id, false, total) {
        Some(transfer) => {
            let received = companion.and_then(|addr| data_connection(addr, cfg, "get", offer.id)).and_then(|(_writer, mut reader)| {
                transfer.attach(reader.get_ref());
                receive_into(&mut reader, files, |n| transfer.add(n))
            });
            transfer.outcome(received)
        }
        None => Err(proto::cancelled_error()),
    };
    if let Err(e) = result {
        for path in &top {
            let _ = if path.is_dir() { std::fs::remove_dir_all(path) } else { std::fs::remove_file(path) };
        }
        let _ = std::fs::remove_dir(dir); // only if empty
        return Err(e);
    }
    Ok(top)
}

/// Sends `files` (each with the name it was offered under) as offer `id`'s
/// bytes.
pub fn put_files(transfers: &Transfers, companion: std::io::Result<SocketAddr>, cfg: &Config, id: u64, files: &[(PathBuf, String)]) -> std::io::Result<()> {
    let total = files.iter().map(|(p, _)| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)).sum();
    let transfer = transfers.begin(id, true, total).ok_or_else(proto::cancelled_error)?;
    let sent = companion.and_then(|addr| data_connection(addr, cfg, "put", id)).and_then(|(mut writer, _reader)| {
        transfer.attach(writer.get_ref());
        proto::send_files(&mut writer, files, |n| transfer.add(n))
    });
    transfer.outcome(sent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    const KEY: &str = "SharedKey0123456";

    fn config() -> Config {
        serde_json::from_value(serde_json::json!({
            "security_key": KEY, "windows_ip": "unused", "machine_name": "mac", "machine_id": 3,
        }))
        .unwrap()
    }

    fn any_case(path: &Path) -> String {
        path.to_string_lossy().to_lowercase()
    }

    #[test]
    fn offers_made_at_once_get_different_ids() {
        let ids: Vec<u64> = (0..1000).map(|_| next_offer_id()).collect();
        assert!(ids.windows(2).all(|w| w[1] > w[0]));
    }

    #[test]
    fn a_fetch_creates_every_file_first_then_fills_them() {
        let dir = std::env::temp_dir().join(format!("mwb-companion-fetch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("one.txt"), b"first").unwrap();
        std::fs::write(src.join("two.txt"), b"second").unwrap();

        // A fake companion serving a "get" for drag 9.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let served = src.clone();
        let companion = std::thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            let read = s.try_clone().unwrap();
            let (mut w, mut r) = proto::open(s, read, KEY).unwrap();
            let hello: Hello = r.read_json(proto::HELLO).unwrap();
            assert_eq!((hello.op.as_deref(), hello.id), (Some("get"), Some(9)));
            proto::send_files(&mut w, &[(served.join("one.txt"), "one.txt".into()), (served.join("two.txt"), "one.txt".into())], |_| {}).unwrap();
        });

        // Two files with the same name, as from two different folders.
        let offer = Offer { id: 9, files: vec![FileInfo { name: "one.txt".into(), size: 5 }, FileInfo { name: "one.txt".into(), size: 6 }] };
        let (_w, mut r) = data_connection(addr, &config(), "get", 9).unwrap();
        let mut created = Vec::new();
        let dst = dir.join("dst");
        let (placeholders, _) = create_placeholders(&offer, &dst, any_case, |p| created.push((p.to_path_buf(), std::fs::metadata(p).unwrap().len()))).unwrap();
        let paths = receive_into(&mut r, placeholders, |_| {}).unwrap();
        companion.join().unwrap();

        assert_eq!(paths, vec![dst.join("one.txt"), dst.join("one (2).txt")]);
        assert_eq!(created, vec![(dst.join("one.txt"), 0), (dst.join("one (2).txt"), 0)], "both exist, empty, before any bytes");
        assert_eq!(std::fs::read(&paths[0]).unwrap(), b"first");
        assert_eq!(std::fs::read(&paths[1]).unwrap(), b"second");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn folders_are_rebuilt_and_only_top_level_items_are_handed_on() {
        let dst = std::env::temp_dir().join(format!("mwb-companion-folders-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dst);
        let names = ["photos/2026/a.jpg", "photos/b.jpg", "photos", "../evil.txt", "photos/2026/a.jpg", "Photos/c.jpg", "docs/readme", "docs/readme/notes.txt"];
        let offer = Offer { id: 1, files: names.iter().map(|n| FileInfo { name: n.to_string(), size: 0 }).collect() };
        let mut created = Vec::new();
        let (files, top) = create_placeholders(&offer, &dst, any_case, |p| created.push(p.to_path_buf())).unwrap();
        assert_eq!(files, vec![
            dst.join("photos/2026/a.jpg"),
            dst.join("photos/b.jpg"),
            dst.join("photos (2)"),
            dst.join("evil.txt"),
            dst.join("photos/2026/a (2).jpg"),
            // Another folder only by case: its own place on a case-blind disk.
            dst.join("Photos (3)/c.jpg"),
            // A file where a folder of the same name also goes.
            dst.join("docs/readme"),
            dst.join("docs/readme (2)/notes.txt"),
        ]);
        assert_eq!(top, vec![dst.join("photos"), dst.join("photos (2)"), dst.join("evil.txt"), dst.join("Photos (3)"), dst.join("docs")]);
        assert_eq!(created, top);
        assert_eq!(top.len(), proto::top_level_count(&offer));
        assert!(files.iter().all(|f| f.is_file()));
        std::fs::remove_dir_all(&dst).unwrap();
    }
}
