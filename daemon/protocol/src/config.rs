// Runtime config + live status, both read/written as JSON files under a
// per-OS data dir (Linux: ~/.local/share/omarchy-mwb-bridge/, macOS:
// ~/Library/Application Support/mwb-mac-bridge/) so each platform's
// front-end (the Omarchy bar widget on Linux, the menu bar app on macOS) can
// configure the daemon and show its connection status without either side
// needing to know about the other's internals. The daemon only reads
// config.json at startup (no live-reload) — the front-end restarts the
// daemon after saving a change, matching how Cameras' go2rtc container is
// restarted after config edits rather than hot-reloaded.

use crate::input_handling::ScreenEdge;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Deserialize, Clone)]
pub struct Config {
    pub security_key: String,
    pub windows_ip: String,
    pub machine_name: String,
    pub machine_id: u32,
    // Which XKB layout/variant the virtual keyboard is compiled with — must
    // match this machine's actual active layout (the Omarchy plugin detects
    // it via `hyprctl getoption input:kb_layout` when saving, rather than
    // this ever being hardcoded to one layout). Defaulted for configs
    // written before these fields existed; "us"/"" is a reasonable fallback,
    // not a real detection.
    #[serde(default = "default_xkb_layout")]
    pub xkb_layout: String,
    #[serde(default)]
    pub xkb_variant: String,
    // Multiplier applied to every scroll-wheel event (vertical and
    // horizontal) before forwarding — see handle_mouse's own comment for why
    // one's needed at all: Wayland's virtual-pointer axis value isn't in the
    // same units as Windows' WHEEL_DELTA, so a fixed baseline conversion is
    // applied first, then this multiplier on top for the user to taste.
    #[serde(default = "default_scroll_speed")]
    pub scroll_speed: f64,
    // macOS only: make the Windows keyboard behave the way it does on
    // Windows (Ctrl+C copies, Home/End, Alt+Tab...) — see the macOS crate's
    // `windows_keys.rs`. Toggled from the menu bar; ignored on Linux.
    #[serde(default = "default_windows_keys")]
    pub windows_keys: bool,
    // Which side of this machine's screen faces the Windows PC in MWB's
    // layout ("left", "right", "top", "bottom"). Only used in PowerToys'
    // "Move mouse relatively" mode, where this machine decides when the
    // cursor leaves for Windows. Optional: learned from where the cursor
    // enters when unset.
    #[serde(default)]
    pub windows_side: Option<String>,
    // Relative mode only: edges that lead to another machine in MWB's layout
    // rather than Windows, as edge -> that machine's MWB id (its number in
    // Windows' MachinePool), e.g. {"right": 3}. Windows is asked to switch
    // straight to it, so the cursor doesn't detour through Windows.
    #[serde(default)]
    pub neighbors: HashMap<String, u32>,
    // macOS only: more Windows PCs this machine can be controlled from (e.g.
    // one at home, one at the office), each with its own PowerToys security
    // key. The bridge connects to whichever one it can reach, trying
    // `windows_ip` first. This machine needs the same `machine_name` in every
    // PC's MWB layout. Ignored on Linux.
    #[serde(default)]
    pub other_windows_pcs: Vec<WindowsPc>,
    // Off by default. When on, the bridge announces itself to Windows after
    // each handshake (a Heartbeat, as real MWB machines send), and Windows
    // adds a machine it doesn't know yet to its `MachinePool` by itself, so
    // that half of the hand-editing goes away. Careful: when Windows learns
    // a new machine that way it also rewrites its layout
    // (`MachineMatrixString`) to the pool's order, which can move machines
    // already there; check the layout in PowerToys afterwards. A machine
    // already in the pool is left alone. A name Windows would misread
    // (not ASCII, over 32 characters, empty, or with `,` or `:`) is never
    // announced: see `mwb_protocol::registrable_name`.
    #[serde(default)]
    pub self_register: bool,
}

#[derive(Deserialize, Clone)]
pub struct WindowsPc {
    pub windows_ip: String,
    pub security_key: String,
}

impl Config {
    /// One config per Windows PC to try, `windows_ip` first: this config
    /// with its `windows_ip`/`security_key` swapped for each of
    /// `other_windows_pcs` in turn.
    pub fn per_windows_pc(&self) -> Vec<Config> {
        let mut all = vec![self.clone()];
        for pc in &self.other_windows_pcs {
            let mut c = self.clone();
            c.windows_ip = pc.windows_ip.clone();
            c.security_key = pc.security_key.clone();
            all.push(c);
        }
        all
    }

    /// `neighbors` with its edge names parsed; unknown names are dropped.
    pub fn neighbor_edges(&self) -> Vec<(ScreenEdge, u32)> {
        self.neighbors.iter().filter_map(|(edge, &id)| Some((ScreenEdge::parse(edge)?, id))).collect()
    }
}

fn default_xkb_layout() -> String {
    "us".to_string()
}

fn default_scroll_speed() -> f64 {
    1.0
}

fn default_windows_keys() -> bool {
    true
}

#[derive(Serialize, Deserialize)]
pub struct Status {
    pub connected: bool,
    pub peer: String,
    pub detail: String,
    pub updated_epoch: u64,
}

#[cfg(target_os = "linux")]
fn data_dir() -> PathBuf {
    let home = std::env::var("HOME").expect("HOME not set");
    PathBuf::from(home).join(".local/share/omarchy-mwb-bridge")
}

#[cfg(target_os = "macos")]
fn data_dir() -> PathBuf {
    let home = std::env::var("HOME").expect("HOME not set");
    PathBuf::from(home).join("Library/Application Support/mwb-mac-bridge")
}

pub fn config_path() -> PathBuf {
    data_dir().join("config.json")
}

fn status_path() -> PathBuf {
    data_dir().join("status.json")
}

/// Returns `None` if the config file is missing or malformed (not yet set up
/// via the plugin's settings form, or mid-write) — the caller should treat
/// this as "not configured yet" and retry, not as a fatal error.
pub fn load_config() -> Option<Config> {
    let text = std::fs::read_to_string(config_path()).ok()?;
    serde_json::from_str(&text).ok()
}

/// Reads back whatever `write_status` last wrote — `None` if the daemon
/// hasn't written a status yet (not yet configured, or this is the very
/// first tick after starting). Best-effort in the same spirit as
/// `write_status`: a missing/malformed file just means "nothing to show
/// yet," not an error worth surfacing to the front-end.
pub fn read_status() -> Option<Status> {
    let text = std::fs::read_to_string(status_path()).ok()?;
    serde_json::from_str(&text).ok()
}

/// Best-effort: a failed status write shouldn't ever take down the
/// connection loop, so errors are silently swallowed.
pub fn write_status(connected: bool, peer: &str, detail: &str) {
    let dir = data_dir();
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let status = Status {
        connected,
        peer: peer.to_string(),
        detail: detail.to_string(),
        updated_epoch: SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
    };
    if let Ok(body) = serde_json::to_string(&status) {
        let _ = write_whole(&status_path(), &body);
    }
}

/// Writes `path` in one step, by way of a file next to it: a reader never
/// finds it half-written, and a crash or a full disk leaves the old one.
/// Keeps the file's permissions, and a link stays a link.
pub fn write_whole(path: &std::path::Path, body: &str) -> std::io::Result<()> {
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut temp = path.clone().into_os_string();
    temp.push(format!(".{}.tmp", std::process::id()));
    let written = std::fs::write(&temp, body).and_then(|()| {
        if let Ok(meta) = std::fs::metadata(&path) {
            std::fs::set_permissions(&temp, meta.permissions())?;
        }
        std::fs::rename(&temp, &path)
    });
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}
