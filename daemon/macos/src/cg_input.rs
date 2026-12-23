// InputSink impl for macOS: posts synthetic mouse/keyboard events via Core
// Graphics (CGEventPost), the same mechanism screen-control/automation apps
// (e.g. Karabiner, Hammerspoon) use — no portal/EIS equivalent needed here,
// but unlike the Linux build this requires the running process to be
// manually granted Accessibility permission (System Settings > Privacy &
// Security > Accessibility) before CGEventPost has any effect; posting
// without it silently does nothing (no error), which is worth remembering
// if input forwarding looks like it's "not working" — check that grant
// first, same category of "convincing false positive" the MWB Windows-side
// toasts turned out to be on the Linux build.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use core_graphics::display::CGDisplay;
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton, EventField, ScrollEventUnit,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::{CGPoint, CGRect};

use mwb_protocol::input_handling::{EdgeExit, InputSink, ModifierState, ScreenEdge};

use crate::keycode_macos::{evdev_to_cgkeycode, evdev_to_media_key};
use crate::windows_keys::{self, Action, AppKind};

/// What a non-modifier key's press was turned into, so its repeats and its
/// release go out as the same key. `None` means the press was consumed
/// (e.g. Win+E opened Finder) and the release is dropped too.
type Rewritten = Option<(u16, CGEventFlags, CGEventTapLocation)>;

// Real MWB/CGEventPost mouse-button index convention: 0=left, 1=right,
// 2=center/middle, and (matching the de facto standard most apps/browsers
// use for NSEvent.buttonNumber, same as X11/evdev's BTN_SIDE/BTN_EXTRA
// ordering) 3=back/side, 4=forward/extra.
const CG_BUTTON_CENTER: i64 = 2;
const CG_BUTTON_SIDE: i64 = 3;
const CG_BUTTON_EXTRA: i64 = 4;

// Apple's own default double-click interval is user-configurable (System
// Settings > Trackpad/Mouse), but there's no simple way to read that
// preference from here — this fixed value matches Apple's own default.
const DOUBLE_CLICK_INTERVAL: Duration = Duration::from_millis(500);
// A second click further than this from the first doesn't count as the
// same click for click-count purposes — keeps a click, a small hand-jitter
// move, then a second click nearby still registering as a double-click,
// while a click somewhere else entirely doesn't.
const DOUBLE_CLICK_DISTANCE: f64 = 5.0;

// Picked for a comfortable, trackpad-like feel at the shared protocol's
// default scroll_speed=1.0 (one Windows wheel click -> ~45px here); tune
// alongside config.json's scroll_speed multiplier if it still feels off.
const PIXELS_PER_SCROLL_UNIT: f64 = 6.0;

// CGEventPost is asynchronous: reading the cursor position back right after
// posting a move can still return where it was *before* that move. Applying
// the next relative delta to that stale position threw movement away and
// jerked the cursor back (stutter), and a click posted there landed a few
// pixels off. So the position we last posted is the truth while we're
// actively moving it, and the live cursor is only re-read after a gap this
// long — by then our own events are processed, and anything else that moved
// it (the Mac's own trackpad, an app warping the cursor) shows up.
const POSITION_RESYNC_AFTER: Duration = Duration::from_millis(60);
// The display layout is re-read at most this often rather than on every
// mouse event (each read is a round trip to the WindowServer).
const DISPLAY_BOUNDS_REFRESH: Duration = Duration::from_secs(1);
// How often relative moves re-check whether the cursor is hidden.
const CURSOR_VISIBILITY_REFRESH: Duration = Duration::from_millis(200);

/// The bounding rectangle across every active display, in Quartz's global
/// coordinate space (origin top-left of the main display; a display to its
/// left/below has negative origin coordinates) — what MWB's 0..=65535
/// absolute coordinates should map fractionally onto so the cursor can
/// actually reach every monitor, not just the main one. Fixed live,
/// 2026-09-22: mapping onto `CGDisplay::main().bounds()` alone left the
/// second monitor completely unreachable, since any fraction beyond the
/// main display's own width/height was clamped right back inside it. Real
/// MWB/Windows has the equivalent concept (SendInput's absolute coordinates
/// span the sending machine's *own* full virtual screen, multi-monitor
/// included) — this is the receiving-side counterpart.
fn virtual_desktop_bounds() -> CGRect {
    let Ok(ids) = CGDisplay::active_displays() else {
        return CGDisplay::main().bounds();
    };
    let mut bounds_iter = ids.into_iter().map(|id| CGDisplay::new(id).bounds());
    let Some(first) = bounds_iter.next() else {
        return CGDisplay::main().bounds();
    };
    let (mut min_x, mut min_y) = (first.origin.x, first.origin.y);
    let (mut max_x, mut max_y) = (first.origin.x + first.size.width, first.origin.y + first.size.height);
    for b in bounds_iter {
        min_x = min_x.min(b.origin.x);
        min_y = min_y.min(b.origin.y);
        max_x = max_x.max(b.origin.x + b.size.width);
        max_y = max_y.max(b.origin.y + b.size.height);
    }
    CGRect::new(&CGPoint::new(min_x, min_y), &core_graphics::geometry::CGSize::new(max_x - min_x, max_y - min_y))
}

/// Whether the system cursor is showing. Games and other apps that capture
/// the mouse for look controls hide it, and while they do the cursor must not
/// leave for Windows at a screen edge. `CGCursorIsVisible` is deprecated, so
/// it's looked up at runtime rather than linked: if it's ever gone, the
/// cursor counts as visible (switching keeps working, just without this guard).
fn cursor_visible() -> bool {
    type CgCursorIsVisible = unsafe extern "C" fn() -> u32;
    static FN: std::sync::OnceLock<Option<CgCursorIsVisible>> = std::sync::OnceLock::new();
    let f = FN.get_or_init(|| unsafe {
        let sym = libc::dlsym(libc::RTLD_DEFAULT, c"CGCursorIsVisible".as_ptr());
        if sym.is_null() { None } else { Some(std::mem::transmute::<*mut libc::c_void, CgCursorIsVisible>(sym)) }
    });
    f.map(|f| unsafe { f() } != 0).unwrap_or(true)
}

pub struct CgInput {
    source: CGEventSource,
    // Media keys posted down and not yet up (NX_KEYTYPE_* values): the
    // system repeats a held one (volume keeps changing) until its up, so
    // `reset_keys` lets go of any a dropped connection left down.
    held_media: std::collections::HashSet<i64>,
    flags: CGEventFlags,
    // Tracked ourselves rather than re-queried from the system before every
    // event: a null CGEventCreate() to read back the live cursor position
    // works too, but keeping our own last-posted position avoids an extra
    // syscall per event and matches what we just told the OS to do anyway.
    pos: CGPoint,
    // When we last posted a mouse event (see POSITION_RESYNC_AFTER).
    last_mouse_post: Option<Instant>,
    bounds: CGRect,
    bounds_read: Instant,
    cursor_shown: bool,
    cursor_shown_read: Option<Instant>,
    // Buttons currently held, oldest first, as (evdev code, down type,
    // button field) — determines whether a move posts as MouseMoved or a
    // *Dragged variant (see `move_absolute`'s doc comment for why this
    // matters: window/text-selection drag tracking specifically listens for
    // the Dragged event types, not MouseMoved with a button field set). A
    // list, so releasing a second button mid-drag keeps the drag going.
    held_buttons: Vec<(u32, CGEventType, Option<i64>)>,
    // Double/triple-click tracking (see `button`'s doc comment) — macOS
    // apps use the click-count field to distinguish a single click from a
    // double-click (e.g. title-bar zoom), which CGEventCreateMouseEvent
    // doesn't infer on its own the way a real hardware click stream does.
    last_click_button: Option<u32>,
    last_click_time: Instant,
    last_click_pos: CGPoint,
    click_count: i64,
    // Windows-style keys (see `windows_keys.rs`). `mods` is the Windows
    // keyboard's own modifier state; whether Ctrl/Win are swapped is decided
    // when each goes down (terminals keep a real Ctrl), and remembered per
    // posted modifier key so its release always matches its press.
    mods: ModifierState,
    ctrl_as_command: bool,
    win_as_control: bool,
    posted_modifiers: HashMap<u32, u16>,
    rewritten: HashMap<u32, Rewritten>,
    app_switch_open: bool,
    win_tapped: bool,
    // Windows sends AltGr as a fake Left Ctrl press right before Right Alt.
    // That Ctrl is released again as soon as Right Alt arrives (see
    // `modifier_key`), and its own release later is dropped.
    altgr_ctrl_cancelled: bool,
}

impl CgInput {
    pub fn new() -> Self {
        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
            .expect("failed to create CGEventSource — is this process sandboxed?");
        let bounds = virtual_desktop_bounds();
        let pos = CGPoint::new(bounds.origin.x + bounds.size.width / 2.0, bounds.origin.y + bounds.size.height / 2.0);
        Self {
            source,
            flags: CGEventFlags::CGEventFlagNull,
            pos,
            last_mouse_post: None,
            bounds,
            bounds_read: Instant::now(),
            cursor_shown: true,
            cursor_shown_read: None,
            held_buttons: Vec::new(),
            last_click_button: None,
            last_click_time: Instant::now(),
            last_click_pos: pos,
            click_count: 1,
            mods: ModifierState::default(),
            ctrl_as_command: true,
            win_as_control: true,
            posted_modifiers: HashMap::new(),
            rewritten: HashMap::new(),
            held_media: std::collections::HashSet::new(),
            app_switch_open: false,
            win_tapped: false,
            altgr_ctrl_cancelled: false,
        }
    }

    fn post_key(&self, keycode: u16, pressed: bool, flags: CGEventFlags, location: CGEventTapLocation, repeat: bool) {
        let Ok(event) = CGEvent::new_keyboard_event(self.source.clone(), keycode, pressed) else {
            eprintln!("(cg_input: failed to create keyboard event)");
            return;
        };
        if repeat {
            event.set_integer_value_field(EventField::KEYBOARD_EVENT_AUTOREPEAT, 1);
        }
        event.set_flags(flags);
        event.post(location);
        input_posted();
    }

    fn modifier_keycode(&self, evdev: u32) -> Option<u16> {
        match evdev {
            windows_keys::EV_LEFTCTRL if self.ctrl_as_command => Some(windows_keys::VK_COMMAND),
            windows_keys::EV_RIGHTCTRL if self.ctrl_as_command => Some(windows_keys::VK_RIGHT_COMMAND),
            windows_keys::EV_LEFTMETA if self.win_as_control => Some(windows_keys::VK_CONTROL),
            windows_keys::EV_RIGHTMETA if self.win_as_control => Some(windows_keys::VK_RIGHT_CONTROL),
            _ => evdev_to_cgkeycode(evdev),
        }
    }

    fn flags_for(&self, state: ModifierState) -> CGEventFlags {
        let mut flags = CGEventFlags::CGEventFlagNull;
        if state.shift {
            flags |= CGEventFlags::CGEventFlagShift;
        }
        if state.ctrl {
            flags |= if self.ctrl_as_command {
                CGEventFlags::CGEventFlagCommand
            } else {
                CGEventFlags::CGEventFlagControl
            };
        }
        // Alt and AltGr both fold into Option: there's no separate "Level 3
        // shift" flag on macOS — AltGr-equivalent characters come from the
        // input source's own Option-key tables once CGEventFlagAlternate is
        // set, so level3 doesn't need its own bit the way Linux/XKB's Mod5 did.
        if state.alt || state.level3 {
            flags |= CGEventFlags::CGEventFlagAlternate;
        }
        // Which Option is held, in the device-dependent low bits real
        // keyboards set (NX_DEVICELALTKEYMASK / NX_DEVICERALTKEYMASK). Apps
        // that treat the two differently need them: Ghostty's
        // `macos-option-as-alt = left` makes Left Option a terminal Alt and
        // leaves Right Option (AltGr) typing characters, but without these
        // bits it can't tell which one is down.
        if state.alt {
            flags |= CGEventFlags::from_bits_retain(0x20);
        }
        if state.level3 {
            flags |= CGEventFlags::from_bits_retain(0x40);
        }
        if state.super_ {
            flags |= if self.win_as_control {
                CGEventFlags::CGEventFlagControl
            } else {
                CGEventFlags::CGEventFlagCommand
            };
        }
        flags
    }

    fn modifier_key(&mut self, evdev: u32, pressed: bool) {
        let is_win = matches!(evdev, windows_keys::EV_LEFTMETA | windows_keys::EV_RIGHTMETA);
        let is_alt = evdev == windows_keys::EV_LEFTALT;

        // AltGr: release the fake Left Ctrl Windows pressed just before it.
        // Left held, the Mac sees Control (or Command, with Windows-style
        // keys) + Option, and AltGr+V types nothing instead of @. The shared
        // modifier tracking already drops it from the flags, but the key
        // itself was already posted as held down.
        if pressed && evdev == windows_keys::EV_RIGHTALT {
            if let Some(ctrl_keycode) = self.posted_modifiers.remove(&windows_keys::EV_LEFTCTRL) {
                self.post_key(ctrl_keycode, false, self.flags, CGEventTapLocation::HID, false);
                self.altgr_ctrl_cancelled = true;
            }
        }
        if !pressed && evdev == windows_keys::EV_LEFTCTRL && std::mem::take(&mut self.altgr_ctrl_cancelled) {
            return;
        }
        let keycode = if pressed {
            let kc = self.modifier_keycode(evdev);
            if let Some(kc) = kc {
                self.posted_modifiers.insert(evdev, kc);
            }
            kc
        } else {
            self.posted_modifiers.remove(&evdev).or_else(|| self.modifier_keycode(evdev))
        };
        if pressed {
            // Asked for just now by `modifiers`, so this doesn't look it up.
            self.win_tapped = is_win && windows_keys::enabled() && windows_keys::focused_app() != AppKind::Off;
        }
        // Alt let go: close the Command+Tab switcher on the app it's showing.
        if !pressed && is_alt && self.app_switch_open {
            self.app_switch_open = false;
            windows_keys::forget_focused_app();
            self.post_key(windows_keys::VK_COMMAND, false, self.flags, CGEventTapLocation::Session, false);
        }
        let Some(keycode) = keycode else {
            eprintln!("(cg_input: no CGKeyCode mapping for evdev code {evdev}, ignoring)");
            return;
        };
        self.post_key(keycode, pressed, self.flags, CGEventTapLocation::HID, false);
        // A Win tap on its own, like the Windows Start menu, opens Spotlight.
        if !pressed && is_win && std::mem::take(&mut self.win_tapped) && windows_keys::enabled() {
            self.post_key(windows_keys::VK_SPACE, true, CGEventFlags::CGEventFlagCommand, CGEventTapLocation::Session, false);
            self.post_key(windows_keys::VK_SPACE, false, CGEventFlags::CGEventFlagCommand, CGEventTapLocation::Session, false);
        }
    }

    /// What this press should turn into under Windows-style keys, or `None`
    /// to forward it unchanged.
    fn windows_rewrite(&mut self, evdev: u32) -> Option<Rewritten> {
        if !windows_keys::enabled() || !windows_keys::needs_context(evdev, self.mods) {
            return None;
        }
        let app = windows_keys::focused_app();
        match windows_keys::rewrite(evdev, self.mods, app, &mut windows_keys::focus_is_text) {
            Action::Raw => None,
            Action::Key(kc, flags) => Some(Some((kc, flags, CGEventTapLocation::HID))),
            Action::SystemShortcut(kc, flags) => Some(Some((kc, flags, CGEventTapLocation::Session))),
            Action::AppSwitch { reverse } => {
                if !self.app_switch_open {
                    self.app_switch_open = true;
                    self.post_key(windows_keys::VK_COMMAND, true, CGEventFlags::CGEventFlagCommand, CGEventTapLocation::Session, false);
                }
                let mut flags = CGEventFlags::CGEventFlagCommand;
                if reverse {
                    flags |= CGEventFlags::CGEventFlagShift;
                }
                Some(Some((windows_keys::VK_TAB, flags, CGEventTapLocation::Session)))
            }
            Action::OpenFinderWindow => {
                let home = std::env::var("HOME").unwrap_or_else(|_| "/".to_string());
                crate::open(&[&home]);
                Some(None)
            }
        }
    }

    /// Releases everything this sink still has held down — buttons, posted
    /// modifier keys, rewritten keys, the app switcher — and forgets the
    /// modifier state. Called whenever a connection starts or ends: a
    /// release lost to a dropped connection otherwise left e.g. Command held
    /// (every later click became a Command-click, and every key a shortcut)
    /// or the left button held (every later move became a drag).
    pub fn reset(&mut self) {
        // A drag cut off by the connection: cancel it before letting go, or
        // the release drops it wherever the cursor is.
        if self.left_button_held() {
            self.post_escape();
        }
        self.release_held_buttons();
        self.reset_keys();
    }

    /// Forgets a pending tap of the Windows key (or Ctrl's AltGr pairing),
    /// so the release that follows isn't taken as a tap: a Windows-key tap
    /// opens Spotlight. For releases made here rather than by the user.
    pub fn forget_taps(&mut self) {
        self.win_tapped = false;
        self.altgr_ctrl_cancelled = false;
    }

    /// The keyboard half of `reset`: lets go of every modifier and key this
    /// sink posted and forgets the modifier state, leaving mouse buttons
    /// alone (control leaving mid-drag must not drop the drag).
    pub fn reset_keys(&mut self) {
        self.forget_taps();
        self.mods = ModifierState::default();
        self.flags = CGEventFlags::CGEventFlagNull;
        for (_, keycode) in std::mem::take(&mut self.posted_modifiers) {
            self.post_key(keycode, false, self.flags, CGEventTapLocation::HID, false);
        }
        for (_, rewritten) in std::mem::take(&mut self.rewritten) {
            if let Some((kc, flags, location)) = rewritten {
                self.post_key(kc, false, flags, location, false);
            }
        }
        if std::mem::take(&mut self.app_switch_open) {
            self.post_key(windows_keys::VK_COMMAND, false, self.flags, CGEventTapLocation::Session, false);
        }
        for media_key in std::mem::take(&mut self.held_media) {
            post_media_key(media_key, false);
        }
        // Decided anew at the next press, see `modifiers`.
        self.ctrl_as_command = windows_keys::enabled();
        self.win_as_control = windows_keys::enabled();
    }

    /// Where the cursor is, in Quartz global coordinates.
    pub fn cursor(&mut self) -> (f64, f64) {
        self.sync_position();
        (self.pos.x, self.pos.y)
    }

    fn release_held_buttons(&mut self) {
        while let Some((_, down_type, field)) = self.held_buttons.pop() {
            let up_type = match down_type {
                CGEventType::LeftMouseDown => CGEventType::LeftMouseUp,
                CGEventType::RightMouseDown => CGEventType::RightMouseUp,
                _ => CGEventType::OtherMouseUp,
            };
            self.sync_position();
            self.post_mouse(up_type, field, Some(self.click_count));
        }
    }

    pub fn left_button_held(&self) -> bool {
        self.held_buttons.iter().any(|b| b.0 == mwb_protocol::input_handling::BTN_LEFT)
    }

    /// Ends a drag that has left for Windows without dropping anything
    /// here: Escape cancels it (the dragged icon slides back), then the left
    /// button is released. Releasing alone would drop the file wherever the
    /// cursor was parked at the screen edge, e.g. moving it to the Desktop.
    /// Real MWB does the same job by releasing over its own helper window.
    pub fn cancel_drag(&mut self) {
        self.post_escape();
        if self.left_button_held() {
            use mwb_protocol::input_handling::InputSink;
            self.button(mwb_protocol::input_handling::BTN_LEFT, false);
        }
    }

    /// Escape, which cancels a drag in progress, then a pause so the drag
    /// session sees it before any release that follows.
    fn post_escape(&mut self) {
        const KVK_ESCAPE: u16 = 53;
        // Without modifiers: a held Ctrl or Alt must not turn it into a
        // shortcut that doesn't cancel the drag.
        let none = CGEventFlags::CGEventFlagNull;
        self.post_key(KVK_ESCAPE, true, none, CGEventTapLocation::HID, false);
        self.post_key(KVK_ESCAPE, false, none, CGEventTapLocation::HID, false);
        std::thread::sleep(Duration::from_millis(50));
    }

    fn desktop_bounds(&mut self) -> CGRect {
        if self.bounds_read.elapsed() >= DISPLAY_BOUNDS_REFRESH {
            self.bounds = virtual_desktop_bounds();
            self.bounds_read = Instant::now();
        }
        self.bounds
    }

    /// Picks up the live cursor position, unless we've posted a mouse event
    /// too recently for it to be trustworthy (see POSITION_RESYNC_AFTER).
    fn sync_position(&mut self) {
        if self.last_mouse_post.is_none_or(|t| t.elapsed() >= POSITION_RESYNC_AFTER)
            && let Ok(e) = CGEvent::new(self.source.clone())
        {
            self.pos = e.location();
        }
    }

    fn cursor_shown(&mut self) -> bool {
        if self.cursor_shown_read.is_none_or(|t| t.elapsed() >= CURSOR_VISIBILITY_REFRESH) {
            self.cursor_shown = cursor_visible();
            self.cursor_shown_read = Some(Instant::now());
        }
        self.cursor_shown
    }

    /// The event type (and button field) a move posts as: a drag of the
    /// earliest still-held button, or a plain move.
    fn move_type(&self) -> (CGEventType, Option<i64>) {
        match self.held_buttons.first() {
            Some((_, CGEventType::LeftMouseDown, _)) => (CGEventType::LeftMouseDragged, None),
            Some((_, CGEventType::RightMouseDown, _)) => (CGEventType::RightMouseDragged, None),
            Some((_, _, field)) => (CGEventType::OtherMouseDragged, *field),
            None => (CGEventType::MouseMoved, None),
        }
    }

    fn post_mouse(&mut self, event_type: CGEventType, button_field: Option<i64>, click_count: Option<i64>) {
        self.post_mouse_with_delta(event_type, button_field, click_count, None);
    }

    fn post_mouse_with_delta(&mut self, event_type: CGEventType, button_field: Option<i64>, click_count: Option<i64>, delta: Option<(i64, i64)>) {
        self.last_mouse_post = Some(Instant::now());
        let Ok(event) = CGEvent::new_mouse_event(self.source.clone(), event_type, self.pos, CGMouseButton::Left) else {
            eprintln!("(cg_input: failed to create mouse event)");
            return;
        };
        event.set_flags(self.flags);
        if let Some(n) = button_field {
            event.set_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER, n);
        }
        if let Some(n) = click_count {
            event.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, n);
        }
        if let Some((dx, dy)) = delta {
            event.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_X, dx);
            event.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y, dy);
        }
        event.post(CGEventTapLocation::HID);
        input_posted();
    }
}

impl Default for CgInput {
    fn default() -> Self {
        Self::new()
    }
}

impl InputSink for CgInput {
    /// `x`/`y` are MWB's 0..=x_extent/0..=y_extent absolute values (always
    /// 0..=65535 in practice — see `handle_mouse`), fractions of the
    /// *receiving* machine's own full screen, same convention Windows'
    /// SendInput(MOUSEEVENTF_ABSOLUTE) uses. Mapped onto the bounding
    /// rectangle across every active display — see `virtual_desktop_bounds`.
    ///
    /// Posts a `*MouseDragged` event instead of plain `MouseMoved` whenever
    /// a button is currently held (`held_buttons`, set by `button` below) —
    /// confirmed live, 2026-09-22, this is required, not cosmetic: window
    /// dragging and title-bar double-click-to-zoom both rely on the
    /// WindowServer's live drag-tracking, which specifically watches for
    /// the Dragged event *types*, not just a MouseMoved event with a button
    /// field set. Posting plain MouseMoved while a button was held meant a
    /// dragged window never visually followed the cursor, only snapping to
    /// its final position on mouse-up.
    fn move_absolute(&mut self, x: u32, y: u32, x_extent: u32, y_extent: u32) {
        let bounds = self.desktop_bounds();
        let fx = x as f64 / x_extent as f64;
        let fy = y as f64 / y_extent as f64;
        let previous = self.pos;
        self.pos = CGPoint::new(bounds.origin.x + fx * bounds.size.width, bounds.origin.y + fy * bounds.size.height);
        // The relative movement, which real mice report alongside the position. Apps that lock
        // and hide the cursor (first-person games, Unity's mouse-look) read only this: without
        // it a posted move looks like no movement at all. Live-reported 2026-10-02 (Adrift's
        // mouse-look didn't turn).
        let delta = ((self.pos.x - previous.x).round() as i64, (self.pos.y - previous.y).round() as i64);
        let (event_type, button_field) = self.move_type();
        self.post_mouse_with_delta(event_type, button_field, None, Some(delta));
    }

    /// Relative mode ("Move mouse relatively" in PowerToys): moves from where
    /// the cursor actually is (an app may have warped or locked it), keeps it
    /// on screen, and posts the raw delta for apps that read movement rather
    /// than position. Reports an edge exit while the cursor is visible, or,
    /// when it's hidden, only once it has really reached that edge — so
    /// mouse-look in a game never hands control back to Windows.
    fn move_relative(&mut self, dx: i32, dy: i32) -> Option<EdgeExit> {
        let bounds = self.desktop_bounds();
        // A hidden cursor may mean an app is warping it (mouse-look), so
        // follow the live position then; otherwise see POSITION_RESYNC_AFTER.
        if self.cursor_shown() {
            self.sync_position();
        } else if let Ok(e) = CGEvent::new(self.source.clone()) {
            self.pos = e.location();
        }
        let current = self.pos;
        let (min_x, min_y) = (bounds.origin.x, bounds.origin.y);
        let (max_x, max_y) = (min_x + bounds.size.width - 1.0, min_y + bounds.size.height - 1.0);
        let (tx, ty) = (current.x + dx as f64, current.y + dy as f64);
        let outside = tx < min_x || tx > max_x || ty < min_y || ty > max_y;

        // Visibility re-checked live at the edge itself: the cached value may
        // be up to CURSOR_VISIBILITY_REFRESH old. A hidden cursor still exits
        // if it's actually at the edge it's being pushed past: apps that hide
        // it while you type (Ghostty's mouse-hide-while-typing, live-reported
        // 2026-11-04 as "can't move the mouse back to the PC") leave it moving
        // normally, while mouse-look locks it or keeps warping it back to the
        // middle, so it never gets there.
        let at_edge = (tx < min_x && current.x <= min_x + 1.0)
            || (tx > max_x && current.x >= max_x - 1.0)
            || (ty < min_y && current.y <= min_y + 1.0)
            || (ty > max_y && current.y >= max_y - 1.0);
        let exit = if !outside || !(at_edge || cursor_visible()) {
            None
        } else if tx < min_x {
            Some(EdgeExit { edge: ScreenEdge::Left, along: (ty - min_y) / bounds.size.height })
        } else if tx > max_x {
            Some(EdgeExit { edge: ScreenEdge::Right, along: (ty - min_y) / bounds.size.height })
        } else if ty < min_y {
            Some(EdgeExit { edge: ScreenEdge::Top, along: (tx - min_x) / bounds.size.width })
        } else if ty > max_y {
            Some(EdgeExit { edge: ScreenEdge::Bottom, along: (tx - min_x) / bounds.size.width })
        } else {
            None
        };

        self.pos = CGPoint::new(tx.clamp(min_x, max_x), ty.clamp(min_y, max_y));
        let (event_type, button_field) = self.move_type();
        self.post_mouse_with_delta(event_type, button_field, None, Some((dx as i64, dy as i64)));
        exit
    }

    /// Posts button down/up, tracking two bits of state real hardware click
    /// streams carry implicitly but `CGEventCreateMouseEvent` doesn't infer
    /// on its own:
    /// - **Held-button state** (`held_buttons`), consumed by `move_absolute`
    ///   above to post drag events instead of plain moves.
    /// - **Click count** (`EventField::MOUSE_EVENT_CLICK_STATE`): a second
    ///   press of the same button, close in time and position to the first
    ///   (Apple's own double-click interval/distance conventions), needs
    ///   `click_count=2` for apps/the WindowServer to recognize it as a
    ///   double-click (e.g. title-bar zoom) rather than two independent
    ///   single clicks — confirmed live, 2026-09-22, double-click-to-zoom
    ///   silently did nothing without this, no error, matching the general
    ///   "looks fine, does nothing" failure mode this whole module has
    ///   already hit a few times. The same count applies to both the down
    ///   and its matching up event, mirroring real click semantics.
    fn button(&mut self, button_code: u32, pressed: bool) {
        use mwb_protocol::input_handling::{BTN_EXTRA, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BTN_SIDE};
        // A click can move focus to another app.
        windows_keys::forget_focused_app();
        // Win+click isn't a tap of the Windows key.
        self.win_tapped = false;
        let (down_type, up_type, button_field) = match button_code {
            BTN_LEFT => (CGEventType::LeftMouseDown, CGEventType::LeftMouseUp, None),
            BTN_RIGHT => (CGEventType::RightMouseDown, CGEventType::RightMouseUp, None),
            BTN_MIDDLE => (CGEventType::OtherMouseDown, CGEventType::OtherMouseUp, Some(CG_BUTTON_CENTER)),
            BTN_SIDE => (CGEventType::OtherMouseDown, CGEventType::OtherMouseUp, Some(CG_BUTTON_SIDE)),
            BTN_EXTRA => (CGEventType::OtherMouseDown, CGEventType::OtherMouseUp, Some(CG_BUTTON_EXTRA)),
            _ => return,
        };

        // Click where the cursor really is: if something else moved it since
        // our last move (the Mac's own trackpad, an app), clicking at our
        // remembered spot would yank it back and click the wrong thing.
        self.sync_position();
        if pressed {
            // A press for a button we think is already down means its
            // release got lost: release it first so the app sees a clean click.
            if let Some(i) = self.held_buttons.iter().position(|b| b.0 == button_code) {
                self.held_buttons.remove(i);
                self.post_mouse(up_type, button_field, Some(self.click_count));
            }
            let now = Instant::now();
            let dx = self.pos.x - self.last_click_pos.x;
            let dy = self.pos.y - self.last_click_pos.y;
            let same_spot = (dx * dx + dy * dy).sqrt() <= DOUBLE_CLICK_DISTANCE;
            self.click_count = if self.last_click_button == Some(button_code)
                && now.duration_since(self.last_click_time) <= DOUBLE_CLICK_INTERVAL
                && same_spot
            {
                self.click_count + 1
            } else {
                1
            };
            self.last_click_button = Some(button_code);
            self.last_click_time = now;
            self.last_click_pos = self.pos;
            self.held_buttons.push((button_code, down_type, button_field));
            self.post_mouse(down_type, button_field, Some(self.click_count));
        } else {
            self.held_buttons.retain(|b| b.0 != button_code);
            self.post_mouse(up_type, button_field, Some(self.click_count));
        }
    }

    /// `value` arrives in `handle_mouse`'s shared ~15-units-per-Windows-click
    /// convention (tuned for Wayland's `axis` semantics). `ScrollEventUnit::
    /// LINE` treats each unit as a full line-of-text jump — confirmed live,
    /// 2026-09-22, as large, jumpy scrolling. `PIXEL` units plus a modest
    /// per-unit scale gives smooth, trackpad-like scrolling instead. Sign
    /// also confirmed live as inverted relative to what `handle_mouse`
    /// already flipped Windows' delta to for Wayland's convention —
    /// negated once more here to correct for CGEvent's opposite convention.
    fn scroll_vertical(&mut self, value: f64) {
        self.win_tapped = false;
        let pixels = -(value * PIXELS_PER_SCROLL_UNIT).round() as i32;
        let Ok(event) = CGEvent::new_scroll_event(self.source.clone(), ScrollEventUnit::PIXEL, 1, pixels, 0, 0) else {
            eprintln!("(cg_input: failed to create scroll event)");
            return;
        };
        event.post(CGEventTapLocation::HID);
        input_posted();
    }

    /// Same PIXEL-unit smoothing as `scroll_vertical`. Sign live-verified
    /// 2026-09-29 (needed no flip, unlike vertical).
    fn scroll_horizontal(&mut self, value: f64) {
        self.win_tapped = false;
        let pixels = (value * PIXELS_PER_SCROLL_UNIT).round() as i32;
        let Ok(event) = CGEvent::new_scroll_event(self.source.clone(), ScrollEventUnit::PIXEL, 2, 0, pixels, 0) else {
            eprintln!("(cg_input: failed to create scroll event)");
            return;
        };
        event.post(CGEventTapLocation::HID);
        input_posted();
    }

    fn key(&mut self, evdev_code: u32, pressed: bool) {
        if windows_keys::is_modifier(evdev_code) {
            self.modifier_key(evdev_code, pressed);
            return;
        }
        if pressed {
            self.win_tapped = false;
            if let Some(rewritten) = self.windows_rewrite(evdev_code) {
                if let Some((kc, flags, location)) = rewritten {
                    self.post_key(kc, true, flags, location, false);
                }
                self.rewritten.insert(evdev_code, rewritten);
                return;
            }
        } else if let Some(rewritten) = self.rewritten.remove(&evdev_code) {
            if let Some((kc, flags, location)) = rewritten {
                self.post_key(kc, false, flags, location, false);
            }
            return;
        }
        if let Some(media_key) = evdev_to_media_key(evdev_code) {
            if pressed {
                self.held_media.insert(media_key);
            } else {
                self.held_media.remove(&media_key);
            }
            post_media_key(media_key, pressed);
            return;
        }
        let Some(keycode) = evdev_to_cgkeycode(evdev_code) else {
            eprintln!("(cg_input: no CGKeyCode mapping for evdev code {evdev_code}, ignoring)");
            return;
        };
        self.post_key(keycode, pressed, self.flags, CGEventTapLocation::HID, false);
    }

    /// Forwards one of Windows' auto-repeat key-downs as a key-down with the
    /// autorepeat field set — what a real Mac keyboard's repeats look like
    /// to apps (some treat a repeat differently from a fresh press). Repeat
    /// delay/rate therefore follow the Windows machine's keyboard settings,
    /// not this Mac's. A rewritten key repeats as what it was rewritten to.
    fn key_repeat(&mut self, evdev_code: u32) {
        match self.rewritten.get(&evdev_code) {
            Some(Some((kc, flags, location))) => self.post_key(*kc, true, *flags, *location, true),
            Some(None) => {}
            None => {
                // Holding a volume key keeps changing the volume, as on an
                // Apple keyboard.
                if let Some(media_key) = evdev_to_media_key(evdev_code) {
                    post_media_key(media_key, true);
                } else if let Some(keycode) = evdev_to_cgkeycode(evdev_code) {
                    self.post_key(keycode, true, self.flags, CGEventTapLocation::HID, true);
                }
            }
        }
    }

    /// Converts the generic `ModifierState` into `CGEventFlags`, stored and
    /// applied to every subsequent event this sink posts (CGEventPost has no
    /// separate "set modifier state" call the way the Wayland virtual-
    /// keyboard protocol does — each event just carries its own flags
    /// field). `numlock` is ignored: unlike Linux/XKB, Mac keypads have no
    /// NumLock lock-state to desync in the first place — numpad CGKeyCodes
    /// always produce digits regardless of any flag.
    ///
    /// With Windows-style keys on, this is also where Ctrl/Win decide whether
    /// they swap: at the moment each goes down, based on which app has focus
    /// (not in terminals, nor where Windows-style keys are off).
    fn modifiers(&mut self, state: ModifierState, _numlock: bool) {
        // Kept until the key is let go, even if the menu's switch changes.
        let swaps = || windows_keys::enabled() && windows_keys::focused_app().swaps_ctrl_and_win();
        if state.ctrl && !self.mods.ctrl {
            self.ctrl_as_command = swaps();
        }
        if state.super_ && !self.mods.super_ {
            self.win_as_control = swaps();
        }
        self.mods = state;
        self.flags = self.flags_for(state);
    }
}

/// Locks this machine's session, in response to Windows' own lock-both-
/// machines double-tap (see `mwb_protocol::input_handling::LockComboDetector`).
/// The classic `CGSession -suspend` trick (`/System/Library/CoreServices/
/// Menu Extras/User.menu/Contents/Resources/CGSession`) — long the standard
/// answer for this — **no longer exists on macOS 26** (confirmed live,
/// 2026-09-23: that path is simply gone). The modern equivalent is the
/// system-wide `Cmd+Ctrl+Q` "Lock Screen" shortcut (Apple menu > Lock
/// Screen; a keyboard shortcut since macOS Ventura), synthesized here via
/// the same `CGEventPost` mechanism the rest of this module already uses —
/// deliberately *not* `osascript`/AppleScript's `System Events` keystroke
/// trick, which would need its own separate Automation permission grant;
/// this needs nothing beyond the Accessibility grant already in place.
///
/// **Posted at `CGEventTapLocation::Session`, not `HID`** — confirmed live,
/// 2026-09-23: `HID` (what every other event this module posts uses, and
/// the first thing tried here) silently did not trigger the Lock Screen
/// global shortcut at all, while `Session` did, immediately. `HID` is the
/// lowest-level tap (before the WindowServer sees anything); Apple's
/// Symbolic Hotkeys manager for a system-wide shortcut like this
/// apparently only watches from `Session` level, unlike ordinary
/// mouse/keyboard input forwarding, which works fine via `HID`. Also ruled
/// out live: `open -a ScreenSaverEngine` (starts the screensaver but
/// doesn't require a password to dismiss on this Mac's current settings,
/// so not equivalent to a real lock here).
///
/// Uses its own fresh `CGEventSource` rather than a live `CgInput`'s, so it
/// can't interfere with that instance's own tracked modifier-flag state.
pub fn lock_screen() {
    const KEY_Q: core_graphics::event::CGKeyCode = 0x0C; // kVK_ANSI_Q
    let Ok(source) = CGEventSource::new(CGEventSourceStateID::HIDSystemState) else {
        eprintln!("(lock: failed to create CGEventSource)");
        return;
    };
    for pressed in [true, false] {
        let Ok(event) = CGEvent::new_keyboard_event(source.clone(), KEY_Q, pressed) else {
            eprintln!("(lock: failed to create keyboard event)");
            return;
        };
        event.set_flags(CGEventFlags::CGEventFlagCommand | CGEventFlags::CGEventFlagControl);
        event.post(CGEventTapLocation::Session);
    }
}

/// Called after each posted key, click, move or scroll. Posted events
/// aren't user activity to macOS's power management: on their own they
/// neither wake a display that has gone to sleep (input arriving after a
/// hotkey switch, which sends no `MachineSwitched`) nor keep it from going
/// to sleep mid-use. So declare activity for them, at most every few
/// seconds; while locked too, since that's someone about to type the
/// password.
fn input_posted() {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::OnceLock;
    const EVERY_MS: u64 = 5_000;
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    // Milliseconds after START of the last declaration, plus one (0: none).
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64 + 1;
    let last = LAST.load(Ordering::Relaxed);
    if (last == 0 || now.saturating_sub(last) >= EVERY_MS) && LAST.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        declare_user_activity(false);
    }
}

/// Tells macOS the user is active, the way input from a real keyboard
/// would: the display wakes if it had dimmed or gone to sleep, and the idle
/// timer (screen saver, display sleep) starts over. Nothing visible moves.
/// With `unless_locked`, a locked screen is left alone (real MWB doesn't
/// wake a machine whose desktop isn't the active one either). Runs on a
/// thread of its own, at most one at a time, since it's a round trip to the
/// power daemon that mustn't hold up input.
pub fn declare_user_activity(unless_locked: bool) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static IN_FLIGHT: AtomicBool = AtomicBool::new(false);
    if IN_FLIGHT.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        if !(unless_locked && screen_locked()) {
            declare_user_activity_now();
        }
        IN_FLIGHT.store(false, Ordering::SeqCst);
    });
}

/// Whether the login session's screen is locked.
fn screen_locked() -> bool {
    use core_foundation::base::{CFType, TCFType};
    use core_foundation::boolean::CFBoolean;
    use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
    use core_foundation::string::CFString;
    unsafe extern "C" {
        fn CGSessionCopyCurrentDictionary() -> CFDictionaryRef;
    }
    // SAFETY: a Copy-rule dictionary, owned (and released) by the wrapper.
    let dict = unsafe { CGSessionCopyCurrentDictionary() };
    if dict.is_null() {
        return false;
    }
    let dict: CFDictionary<CFString, CFType> = unsafe { CFDictionary::wrap_under_create_rule(dict) };
    dict.find(CFString::from_static_string("CGSSessionScreenIsLocked"))
        .and_then(|v| v.downcast::<CFBoolean>())
        .is_some_and(|b| b.into())
}

fn declare_user_activity_now() {
    use core_foundation::base::TCFType;
    use core_foundation::string::{CFString, CFStringRef};
    use std::sync::atomic::{AtomicU32, Ordering};
    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPMAssertionDeclareUserActivity(name: CFStringRef, user_type: u32, assertion_id: *mut u32) -> i32;
    }
    const USER_ACTIVE_LOCAL: u32 = 0;
    // Reusing the assertion each time updates it instead of piling up new ones.
    static ASSERTION: AtomicU32 = AtomicU32::new(0);
    let name = CFString::new("Mouse Without Borders: someone is using Windows");
    let mut id = ASSERTION.load(Ordering::Relaxed);
    // SAFETY: a valid CFString and a pointer to a u32 for the assertion ID.
    let result = unsafe { IOPMAssertionDeclareUserActivity(name.as_concrete_TypeRef(), USER_ACTIVE_LOCAL, &mut id) };
    if result == 0 {
        ASSERTION.store(id, Ordering::Relaxed);
    } else {
        eprintln!("(cg_input: couldn't declare user activity: IOKit error {result:#x})");
    }
}

/// A CGEventRef, typed so objc2 can check `-[NSEvent CGEvent]`'s return
/// type (`^{__CGEvent=}`) in debug builds; a `*const c_void` fails that check.
#[allow(non_camel_case_types)]
#[repr(C)]
struct __CGEvent {
    _private: [u8; 0],
}

// SAFETY: an opaque struct only ever used behind a pointer, encoded as
// AppKit declares it.
unsafe impl objc2::encode::RefEncode for __CGEvent {
    const ENCODING_REF: objc2::encode::Encoding = objc2::encode::Encoding::Pointer(&objc2::encode::Encoding::Struct("__CGEvent", &[]));
}

/// Builds a media key (an `NX_KEYTYPE_*` value) the way an Apple keyboard
/// sends one: an `NSSystemDefined` event of subtype 8 (aux control
/// button), with the key and its down (0xA) or up (0xB) state in `data1`,
/// and hands its CGEvent to `f`. Core Graphics can't make these itself, so
/// it goes through NSEvent, which is fine off the main thread for creating
/// an event.
fn with_media_key_event(media_key: i64, pressed: bool, f: impl FnOnce(*const __CGEvent)) {
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};
    use objc2_foundation::NSPoint;
    const NS_SYSTEM_DEFINED: u64 = 14;
    const AUX_CONTROL_BUTTONS: i16 = 8;
    let state: i64 = if pressed { 0xA } else { 0xB };
    let flags: u64 = (state as u64) << 8;
    let data1: isize = ((media_key << 16) | (state << 8)) as isize;
    objc2::rc::autoreleasepool(|_| {
        // SAFETY: NSEvent's documented factory method with its documented
        // argument types; a nil context is allowed.
        let event: *mut AnyObject = unsafe {
            msg_send![
                class!(NSEvent),
                otherEventWithType: NS_SYSTEM_DEFINED,
                location: NSPoint::new(0.0, 0.0),
                modifierFlags: flags,
                timestamp: 0.0f64,
                windowNumber: 0isize,
                context: std::ptr::null_mut::<AnyObject>(),
                subtype: AUX_CONTROL_BUTTONS,
                data1: data1,
                data2: -1isize
            ]
        };
        if event.is_null() {
            eprintln!("(cg_input: couldn't create a media key event)");
            return;
        }
        // SAFETY: `CGEvent` returns a CGEventRef owned by the NSEvent, which
        // the autorelease pool keeps alive until `f` is done with it.
        let cg_event: *const __CGEvent = unsafe { msg_send![event, CGEvent] };
        if !cg_event.is_null() {
            f(cg_event);
        }
    });
}

/// Posts a media key (see `with_media_key_event`).
fn post_media_key(media_key: i64, pressed: bool) {
    unsafe extern "C" {
        fn CGEventPost(tap: u32, event: *const __CGEvent);
    }
    // SAFETY: a valid CGEventRef; 0 is kCGHIDEventTap.
    with_media_key_event(media_key, pressed, |event| unsafe { CGEventPost(0, event) });
    input_posted();
}

#[cfg(test)]
mod media_key_tests {
    #[test]
    fn a_media_key_event_can_be_built() {
        // Builds (never posts) one, which also checks the Objective-C types
        // in a debug build.
        let mut built = false;
        super::with_media_key_event(0, true, |event| built = !event.is_null());
        assert!(built);
    }
}
