// When and where to connect after a connection to Windows ended or failed.
// It takes RECONNECT_FIRST after a connection that got through the handshake
// and lasted RECONNECT_WORKED, then doubles up to RECONNECT_MAX while
// attempts keep failing.

use std::time::Duration;

pub const RECONNECT_FIRST: Duration = Duration::from_millis(250);
pub const RECONNECT_MAX: Duration = Duration::from_secs(4);
pub const RECONNECT_WORKED: Duration = Duration::from_secs(5);

/// The wait after one of `previous`: `worked`, for the last connection.
pub fn next_delay(previous: Duration, worked: bool) -> Duration {
    if worked { RECONNECT_FIRST } else { (previous * 2).min(RECONNECT_MAX) }
}

/// Which Windows PC to try after PC `i` of `count`: the same one again if
/// its session got through the handshake (a real connection that dropped),
/// else the next. Deciding by handshake rather than by how long the attempt
/// took matters: a PC that is on the network but not listening only fails
/// after every address has timed out (~15s), which looked like a real
/// connection and kept the loop on that PC forever (seen live 2026-11-14).
pub fn next_pc(i: usize, count: usize, handshook: bool) -> usize {
    if handshook { i } else { (i + 1) % count }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_a_pc_that_completed_the_handshake() {
        assert_eq!(next_pc(0, 2, true), 0);
        assert_eq!(next_pc(1, 2, true), 1);
    }

    #[test]
    fn moves_on_from_a_pc_that_never_completed_the_handshake() {
        // Unreachable, slow to time out, or the wrong key: all the same.
        assert_eq!(next_pc(0, 2, false), 1);
        assert_eq!(next_pc(1, 2, false), 0);
    }

    #[test]
    fn reconnects_back_off_until_a_connection_works() {
        let mut delay = RECONNECT_FIRST;
        let waits: Vec<u128> = (0..6).map(|_| { delay = next_delay(delay, false); delay.as_millis() }).collect();
        assert_eq!(waits, vec![500, 1000, 2000, 4000, 4000, 4000]);
        assert_eq!(next_delay(RECONNECT_MAX, true), RECONNECT_FIRST);
        assert_eq!(next_delay(Duration::from_millis(250), true), Duration::from_millis(250));
    }

    #[test]
    fn a_single_pc_is_always_retried() {
        assert_eq!(next_pc(0, 1, false), 0);
        assert_eq!(next_pc(0, 1, true), 0);
    }
}
