// What both bridges' clipboard watchers need to decide whether something on
// the local clipboard is a new copy to send to Windows. OS-agnostic: each
// platform reads its own clipboard and brings its own content type.

use std::time::{Duration, Instant, SystemTime};

/// What this clipboard and Windows' are both known to hold: the content last
/// applied from Windows, or last sent there. The watcher asks `is_new` about
/// whatever a clipboard change left behind.
///
/// It only recognizes our own echo and a program writing the same thing
/// again right after, not "has this ever been synced": copying X, then Y,
/// then X again is three copies, wherever the first X came from, and so is
/// copying X again later (Windows may have moved on to something it never
/// told us about).
pub struct Synced<T> {
    content: Option<T>,
    /// When the watcher last saw it here; `None` until it first does, which
    /// may take a while after it was applied.
    seen: Option<Instant>,
    /// How many times something from Windows was put on the clipboard.
    applied: u64,
}

/// The same content again within this long is the same copy, not a new one:
/// a clipboard manager writing it back, or a watcher that polls. Seeing it
/// starts the wait over.
const SAME_COPY: Duration = Duration::from_secs(5);

impl<T: PartialEq> Synced<T> {
    /// `at_start`: what's on the clipboard already, which isn't sent.
    pub fn new(at_start: Option<T>) -> Self {
        Self { seen: at_start.is_some().then(Instant::now), content: at_start, applied: 0 }
    }

    /// Puts `content` from Windows on the clipboard with `write`, so that
    /// the watcher won't send it back. If that fails, finding it there
    /// later is a real copy of it. Called with the lock held that the
    /// watcher needs for `is_new`.
    pub fn apply<E>(&mut self, content: T, write: impl FnOnce() -> Result<(), E>) -> Result<(), E> {
        let result = write();
        *self = Self { content: result.is_ok().then_some(content), seen: None, applied: self.applied + 1 };
        result
    }

    /// Forgets what the clipboards hold: after a pause in syncing, whatever
    /// is copied next is a new copy.
    pub fn forget(&mut self) {
        (self.content, self.seen) = (None, None);
    }

    /// Changes with every `apply`. What the watcher read from the clipboard
    /// before one is out of date after it, and mustn't go to `is_new`: it
    /// would look like a new copy, though it may have come from Windows
    /// itself.
    pub fn applied(&self) -> u64 {
        self.applied
    }

    /// Whether `current`, just found on the clipboard, is a new copy to
    /// send. If so it counts as synced from now on.
    pub fn is_new(&mut self, current: T) -> bool {
        self.is_new_at(current, Instant::now())
    }

    fn is_new_at(&mut self, current: T, now: Instant) -> bool {
        let same = self.content.as_ref() == Some(&current)
            && self.seen.is_none_or(|at| now.saturating_duration_since(at) < SAME_COPY);
        (self.content, self.seen) = (Some(current), Some(now));
        !same
    }
}

/// A copy made here that couldn't be sent for this long (no connection to
/// Windows) isn't sent any more: by then Windows may hold something newer,
/// or the next connection may be to another PC altogether.
pub const COPY_KEEPS_FOR: Duration = Duration::from_secs(30);

/// Whether a copy made at `copied` is too old to send now. Goes by the wall
/// clock, which also counts the time asleep.
pub fn too_old_to_send(copied: SystemTime) -> bool {
    copied.elapsed().is_ok_and(|age| age > COPY_KEEPS_FOR)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_windows_sent_is_not_sent_back() {
        let mut synced = Synced::new(None);
        synced.apply("X", || Ok::<_, ()>(())).unwrap();
        let t = Instant::now();
        assert!(!synced.is_new_at("X", t));
        // A clipboard manager writing it back a moment later.
        assert!(!synced.is_new_at("X", t + Duration::from_secs(2)));
    }

    #[test]
    fn copying_again_what_windows_sent_is_sent() {
        let mut synced = Synced::new(None);
        synced.apply("X", || Ok::<_, ()>(())).unwrap();
        assert!(!synced.is_new("X"));
        assert!(synced.is_new("Y"));
        assert!(synced.is_new("X"));
    }

    #[test]
    fn what_windows_sent_before_a_pause_is_sent_when_copied_after_it() {
        let mut synced = Synced::new(None);
        // Paused before the watcher ever saw it here.
        synced.apply("X", || Ok::<_, ()>(())).unwrap();
        synced.forget();
        assert!(synced.is_new("X"));
    }

    #[test]
    fn a_read_from_before_windows_content_arrived_can_be_told() {
        let mut synced = Synced::new(None);
        let before = synced.applied();
        synced.apply("X", || Ok::<_, ()>(())).unwrap();
        assert_ne!(synced.applied(), before);
        let before = synced.applied();
        synced.is_new("Y");
        assert_eq!(synced.applied(), before);
    }

    #[test]
    fn what_could_not_be_put_on_the_clipboard_is_sent_when_copied() {
        let mut synced = Synced::new(None);
        synced.apply("X", || Err(())).unwrap_err();
        assert!(synced.is_new("X"));
    }

    #[test]
    fn copying_the_same_thing_again_later_is_sent() {
        let mut synced = Synced::new(None);
        let t = Instant::now();
        assert!(synced.is_new_at("X", t));
        assert!(!synced.is_new_at("X", t + Duration::from_secs(1)));
        assert!(synced.is_new_at("X", t + Duration::from_secs(60)));
    }

    #[test]
    fn a_watcher_that_polls_sends_a_copy_once() {
        let mut synced = Synced::new(None);
        let t = Instant::now();
        assert!(synced.is_new_at("X", t));
        assert!((1..100).all(|i| !synced.is_new_at("X", t + Duration::from_millis(500 * i))));
    }

    #[test]
    fn what_is_on_the_clipboard_at_the_start_is_not_sent() {
        let mut synced = Synced::new(Some("old"));
        assert!(!synced.is_new("old"));
        assert!(synced.is_new("new"));
    }

    #[test]
    fn only_a_recent_copy_waits_for_a_connection() {
        let now = SystemTime::now();
        assert!(!too_old_to_send(now - Duration::from_secs(5)));
        assert!(too_old_to_send(now - Duration::from_secs(3600)));
        // The clock was set back meanwhile.
        assert!(!too_old_to_send(now + Duration::from_secs(3600)));
    }
}
