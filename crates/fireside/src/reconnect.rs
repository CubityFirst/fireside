//! Automatic reconnection. A server that drops, or can't be reached, is tried again in the
//! background, waiting longer after each failure in a row ([`BACKOFF_MS`]). Clicking it in the
//! rail, or its Reconnect button, tries at once.
//!
//! Nothing retries by itself after a kick or ban, a refusal another try won't change (anything
//! but a full server), or a certificate that doesn't match the pinned one: those need you.

use fireside_core::FINGERPRINT_MISMATCH;
use rune::{Cx, Tx, WakeKey};

use crate::slow_mode::now_ms;
use crate::state::{Server, State, Status};

/// The timer for the next background attempt.
const WAKE: WakeKey = WakeKey::new(0x7265_636f_6e6e);

/// Wait before trying again after one, two, … failures in a row. The last one repeats.
const BACKOFF_MS: [i64; 6] = [2_000, 5_000, 10_000, 20_000, 30_000, 60_000];

/// A server's background retry schedule.
#[derive(Debug, Default)]
pub struct Retry {
    /// Attempts that failed since it was last online.
    failures: u32,
    /// When to try again, Unix milliseconds. `None` while online or connecting, and when it
    /// won't retry by itself.
    at: Option<i64>,
    /// This connection ended in a way another try won't fix.
    hopeless: bool,
}

impl Retry {
    /// An attempt is starting.
    pub fn attempting(&mut self) {
        self.at = None;
        self.hopeless = false;
    }

    /// Online: the next drop starts from the shortest wait again.
    pub fn connected(&mut self) {
        *self = Self::default();
    }

    /// Kicked, banned or refused: wait for you to reconnect.
    pub fn give_up(&mut self) {
        self.hopeless = true;
        self.at = None;
    }

    /// Whether it's tried again by itself after ending for `reason`.
    pub fn tries_again(&self, reason: &str) -> bool {
        !self.hopeless && reason != "disconnected" && !reason.contains(FINGERPRINT_MISMATCH)
    }

    /// The connection ended, for the core's `reason`. `"disconnected"` means this client
    /// closed it.
    pub fn ended(&mut self, reason: &str, now: i64) {
        if !self.tries_again(reason) {
            self.at = None;
            return;
        }
        let wait = BACKOFF_MS[(self.failures as usize).min(BACKOFF_MS.len() - 1)];
        self.failures += 1;
        self.at = Some(now + wait);
    }

    /// Another try waits for you.
    pub fn given_up(&self) -> bool {
        self.hopeless
    }

    /// Has it failed since it was last online? Then an attempt is a reconnect.
    pub fn retrying(&self) -> bool {
        self.failures > 0
    }

    /// Whole seconds until the next background attempt, rounded up.
    pub fn seconds_left(&self, now: i64) -> Option<i64> {
        self.at.map(|at| ((at - now).max(0) + 999) / 1000)
    }
}

/// Down, so a scheduled retry still applies. Anything else (a stale schedule from an
/// earlier connection's late event) is ignored.
fn down(s: &Server) -> bool {
    matches!(s.status, Status::Failed(_) | Status::Offline)
}

impl State {
    /// Starts every background attempt that's due, then arms the timer for the next one. Runs
    /// from `poll` and after each core event. True when it started one.
    pub fn reconnect_due(&mut self, tx: &mut Tx) -> bool {
        let now = now_ms();
        let mut started = false;
        for i in 0..self.servers.len() {
            let s = &self.servers[i];
            if down(s) && s.retry.at.is_some_and(|at| at <= now) {
                self.connect(i);
                started = true;
            }
        }
        // Nothing to cancel when none is waiting: a leftover wake polls once and finds nothing due.
        if let Some(at) = self.servers.iter().filter(|s| down(s)).filter_map(|s| s.retry.at).min() {
            tx.wake_at_unix_key(WAKE, at);
        }
        started
    }

    /// Clicked in the rail: a server waiting to retry tries now instead.
    pub fn retry_now(&mut self, index: usize) {
        if self.servers.get(index).is_some_and(|s| down(s) && s.retry.at.is_some()) {
            self.connect(index);
        }
    }
}

/// Rebuilds the view when the selected server's countdown changes.
pub fn wake(s: &State, cx: &mut Cx<State>) {
    let Some(server) = s.current().filter(|s| down(s)) else { return };
    let Some(at) = server.retry.at else { return };
    let now = now_ms();
    // The label rounds up, so it changes as the remainder crosses a whole second.
    let step = match (at - now).max(0) % 1000 {
        0 => 1000,
        ms => ms,
    };
    cx.wake_at_unix(now + step);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_longer_after_each_failure_and_resets_once_online() {
        let mut r = Retry::default();
        let mut waits = Vec::new();
        for _ in 0..8 {
            r.attempting();
            r.ended("couldn't reach host: timed out", 0);
            waits.push(r.at.unwrap());
        }
        assert_eq!(waits, [2_000, 5_000, 10_000, 20_000, 30_000, 60_000, 60_000, 60_000]);
        assert!(r.retrying());
        r.connected();
        r.ended("connection lost", 100);
        assert_eq!(r.at, Some(2_100));
    }

    #[test]
    fn leaves_it_to_you_when_another_try_wont_help() {
        let mut r = Retry::default();
        r.ended("disconnected", 0);
        assert_eq!(r.at, None, "this client closed it");

        r.give_up();
        r.ended("rejected: banned: spam", 0);
        assert_eq!(r.at, None, "kicked, banned or refused");

        r.attempting();
        r.ended(&format!("{FINGERPRINT_MISMATCH} (it may have been reinstalled)"), 0);
        assert_eq!(r.at, None, "a certificate change needs a person to look at it");

        r.attempting();
        r.ended("connection lost", 0);
        assert!(r.at.is_some(), "a new attempt clears the refusal");
    }

    #[test]
    fn counts_down_in_whole_seconds() {
        let r = Retry { at: Some(10_000), ..Default::default() };
        assert_eq!(r.seconds_left(0), Some(10));
        assert_eq!(r.seconds_left(1), Some(10));
        assert_eq!(r.seconds_left(9_001), Some(1));
        assert_eq!(r.seconds_left(12_000), Some(0));
    }
}
