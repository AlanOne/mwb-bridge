// Notifications for what would otherwise only be in the log: something the
// user copied or dragged that didn't get through. macOS asks once whether
// the app may show them; if not, the log still has everything.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use block2::RcBlock;
use objc2::runtime::Bool;
use objc2_foundation::{NSBundle, NSError, NSString};
use objc2_user_notifications::{UNAuthorizationOptions, UNMutableNotificationContent, UNNotificationRequest, UNUserNotificationCenter};

/// Several transfers can fail together, and for the same reason: the same
/// notification again within this long isn't shown.
const REPEAT_AFTER: Duration = Duration::from_secs(10);

const NO_NOTIFICATIONS: &str = "(notifications: not allowed, problems are only logged; System Settings > Notifications changes that)";
/// UNErrorCodeNotificationsNotAllowed.
const NOT_ALLOWED: isize = 1;

/// The notification center, or `None` when not running as the packaged app
/// (`cargo run`, tests): asking for it without a bundle raises an exception.
fn center() -> Option<objc2::rc::Retained<UNUserNotificationCenter>> {
    NSBundle::mainBundle().bundleIdentifier()?;
    Some(UNUserNotificationCenter::currentNotificationCenter())
}

/// Asks macOS whether notifications may be shown. It only shows its
/// question the first time.
pub fn ask_permission() {
    let Some(center) = center() else { return };
    let answered = RcBlock::new(|granted: Bool, error: *mut NSError| {
        // SAFETY: null, or an error that lives as long as this call.
        match unsafe { error.as_ref() } {
            // How macOS answers after "Don't Allow", now or earlier.
            Some(e) if e.code() == NOT_ALLOWED => println!("{NO_NOTIFICATIONS}"),
            Some(e) => eprintln!("(notifications: macOS refused them: {})", e.localizedDescription()),
            None if !granted.as_bool() => println!("{NO_NOTIFICATIONS}"),
            None => {}
        }
    });
    center.requestAuthorizationWithOptions_completionHandler(UNAuthorizationOptions::Alert, &answered);
}

/// Tells the user that something didn't get through. Safe from any thread.
pub fn problem(title: &str, body: &str) {
    println!("{} [notify] {title}: {body}", crate::timestamp());
    let Some(center) = center() else { return };
    static LAST: Mutex<Option<(String, Instant)>> = Mutex::new(None);
    if !is_new(&mut LAST.lock().unwrap(), &format!("{title}\n{body}"), Instant::now()) {
        return;
    }
    objc2::rc::autoreleasepool(|_| {
        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str(title));
        content.setBody(&NSString::from_str(body));
        // Unique, or it would replace the last one.
        let id = NSString::from_str(&format!("problem-{}", rand::random::<u64>()));
        let request = UNNotificationRequest::requestWithIdentifier_content_trigger(&id, &content, None);
        center.addNotificationRequest_withCompletionHandler(&request, None);
    });
}

struct Problem {
    title: String,
    body: String,
}

/// Every copy is offered to the other machine, also one only meant for a
/// paste right where it was made. So a problem with a copy is only shown
/// once control has gone to the other machine since, and not at all if
/// something newer is copied first. Copies go by a number that rises with
/// each one.
pub struct CopyProblems {
    /// The latest copy when control last went over, and when that was.
    crossed: Option<(u64, Instant)>,
    held: Vec<(u64, Problem)>,
}

/// Copies made here (by `clipboard::generation`) and on Windows (by
/// arrival).
pub static TO_WINDOWS: Mutex<CopyProblems> = Mutex::new(CopyProblems::new());
pub static FROM_WINDOWS: Mutex<CopyProblems> = Mutex::new(CopyProblems::new());

/// A copy noticed this soon after control went over was made before: the
/// clipboard is only looked at every half second.
const COPIED_BEFORE: Duration = Duration::from_secs(2);

impl CopyProblems {
    const fn new() -> Self {
        Self { crossed: None, held: Vec::new() }
    }

    fn cross(&mut self, latest: u64, now: Instant) -> Vec<Problem> {
        self.crossed = Some((latest, now));
        self.held.drain(..).filter(|(copy, _)| *copy == latest).map(|(_, problem)| problem).collect()
    }

    fn copy(&mut self, copy: u64, now: Instant) {
        self.held.clear();
        if let Some((crossed, at)) = &mut self.crossed
            && now.saturating_duration_since(*at) < COPIED_BEFORE
        {
            *crossed = copy;
        }
    }

    /// The problem back, if it's to be shown now.
    fn add(&mut self, copy: u64, problem: Problem) -> Option<Problem> {
        if self.crossed.is_some_and(|(crossed, _)| crossed == copy) {
            return Some(problem);
        }
        self.held.push((copy, problem));
        None
    }
}

/// Control went to the machine `problems`' copies go to; `latest` is the
/// last one made.
pub fn crossed(problems: &Mutex<CopyProblems>, latest: u64) {
    let show = problems.lock().unwrap().cross(latest, Instant::now());
    for p in show {
        problem(&p.title, &p.body);
    }
}

/// `copy` was just made.
pub fn copied(problems: &Mutex<CopyProblems>, copy: u64) {
    problems.lock().unwrap().copy(copy, Instant::now());
}

/// `copy` didn't get through, or not all of it.
pub fn copy_problem(problems: &Mutex<CopyProblems>, copy: u64, title: &str, body: &str) {
    let p = Problem { title: title.to_string(), body: body.to_string() };
    let show = problems.lock().unwrap().add(copy, p);
    match show {
        Some(p) => problem(&p.title, &p.body),
        None => println!("{} [notify] Held until it matters: {title}: {body}", crate::timestamp()),
    }
}

/// File names for a notification: the first few, and how many more.
pub fn names<S: AsRef<str>>(names: &[S]) -> String {
    const SHOWN: usize = 3;
    let shown: Vec<&str> = names.iter().take(SHOWN).map(AsRef::as_ref).collect();
    match names.len().saturating_sub(SHOWN) {
        0 => shown.join(", "),
        more => format!("{} and {more} more", shown.join(", ")),
    }
}

/// Whether `text` isn't what was last shown, or that was a while ago.
fn is_new(last: &mut Option<(String, Instant)>, text: &str, now: Instant) -> bool {
    if last.as_ref().is_some_and(|(shown, at)| shown == text && now.saturating_duration_since(*at) < REPEAT_AFTER) {
        return false;
    }
    *last = Some((text.to_string(), now));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_problem_is_shown_once_in_a_while() {
        let (t, mut last) = (Instant::now(), None);
        assert!(is_new(&mut last, "a", t));
        assert!(!is_new(&mut last, "a", t + Duration::from_secs(1)));
        assert!(is_new(&mut last, "b", t + Duration::from_secs(1)));
        assert!(is_new(&mut last, "b", t + Duration::from_secs(60)));
    }

    #[test]
    fn a_copy_problem_waits_until_control_goes_over() {
        let problem = |title: &str| Problem { title: title.into(), body: String::new() };
        let titles = |list: Vec<Problem>| list.into_iter().map(|p| p.title).collect::<Vec<_>>();
        let t = Instant::now();
        let later = |s| t + Duration::from_secs(s);
        let mut p = CopyProblems::new();
        // Copied for a paste here: something newer comes, nothing is shown.
        p.copy(1, t);
        assert!(p.add(1, problem("one")).is_none());
        p.copy(2, later(5));
        assert_eq!(titles(p.cross(2, later(6))), Vec::<String>::new());
        // Held until control goes over, and shown once.
        p.copy(3, later(20));
        assert!(p.add(3, problem("three")).is_none());
        assert_eq!(titles(p.cross(3, later(30))), ["three"]);
        assert_eq!(titles(p.cross(3, later(40))), Vec::<String>::new());
        // Failing after control went over: shown at once.
        assert!(p.add(3, problem("late")).is_some());
        // Copied and gone before the copy was noticed.
        p.copy(4, later(41));
        assert!(p.add(4, problem("four")).is_some());
        p.copy(5, later(60));
        assert!(p.add(5, problem("five")).is_none());
    }

    #[test]
    fn long_lists_of_names_are_cut_short() {
        assert_eq!(names(&["a", "b"]), "a, b");
        assert_eq!(names(&["a", "b", "c", "d", "e"]), "a, b, c and 2 more");
    }
}
