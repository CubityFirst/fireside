//! Automatic reconnection. A server that drops, or can't be reached, is tried again in the
//! background, waiting longer after each failure in a row ([`BACKOFF_MS`]), but for the first minutes
//! never long while nobody answers at all ([`UNANSWERED_MS`]). Clicking it in the rail, or its
//! Reconnect button, tries at once.
//!
//! Nothing retries by itself after a kick or ban, a refusal another try won't change (anything
//! but a full server), or a certificate that doesn't match the pinned one: those need you.

use std::hash::{DefaultHasher, Hash, Hasher};

use fireside_core::FINGERPRINT_MISMATCH;
use rune::{Cx, Tx, WakeKey};

use crate::slow_mode::now_ms;
use crate::state::{Server, State, Status};

/// The timer for the next background attempt.
const WAKE: WakeKey = WakeKey::new(0x7265_636f_6e6e);

/// Wait before trying again after one, two, … failures in a row. The last one repeats.
const BACKOFF_MS: [i64; 6] = [2_000, 5_000, 10_000, 20_000, 30_000, 60_000];

/// Longest wait after an attempt nobody answered: more likely than not it's your network that's
/// down, and you're waiting for it. An attempt nobody answers costs a server nothing.
const UNANSWERED_MS: i64 = 10_000;
/// How long that goes on. After this the server is probably gone.
const UNANSWERED_FOR_MS: i64 = 10 * 60_000;

/// Whether an attempt ended for `reason` without hearing from anybody: no address, no network or no
/// answer.
fn unanswered(reason: &str) -> bool {
    // "aborted by peer", "closed by peer", or a site's "answered 502": something is there.
    let answered = reason.contains("by peer") || reason.contains(" answered ");
    let unknown = ["couldn't resolve", "none of "].iter().any(|s| reason.starts_with(s));
    unknown || reason.ends_with(" has no addresses") || (reason.starts_with("couldn't reach") && !answered)
}

/// Up to a quarter less than `wait`, so that everyone a server lost at the same moment doesn't come back
/// to it at the same moment too. The millisecond an attempt failed, `now`, is as good as a dice: it's never
/// the same for everyone.
fn spread(wait: i64, now: i64) -> i64 {
    let mut dice = DefaultHasher::new();
    now.hash(&mut dice);
    wait - (dice.finish() % (wait as u64 / 4 + 1)) as i64
}

/// A server's background retry schedule.
#[derive(Debug, Default)]
pub struct Retry {
    /// Attempts that failed since it was last online.
    failures: u32,
    /// When it was first tried again without an answer since then, Unix milliseconds.
    unanswered_since: Option<i64>,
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
        let mut wait = BACKOFF_MS[(self.failures as usize).min(BACKOFF_MS.len() - 1)];
        if unanswered(reason) {
            let since = *self.unanswered_since.get_or_insert(now);
            // Not when the clock was set back either, which could go on for days.
            if wait >= UNANSWERED_MS && (0..UNANSWERED_FOR_MS).contains(&(now - since)) {
                wait = spread(UNANSWERED_MS, now);
            }
        } else {
            self.unanswered_since = None;
        }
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
            r.ended("rejected: server is full", 0);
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

    /// The waits of an app that lost its connection at `start`, and whose attempts each take `taking` ms
    /// to fail for `reason`, for `hours`.
    fn waits(reason: &str, start: i64, taking: i64, hours: i64) -> Vec<(i64, i64)> {
        let (mut r, mut now, mut waits) = (Retry::default(), start, Vec::new());
        r.ended("connection lost", now);
        while now - start < hours * 3_600_000 {
            now = r.at.unwrap() + taking;
            r.attempting();
            r.ended(reason, now);
            waits.push((now, r.at.unwrap() - now));
        }
        waits
    }

    #[test]
    fn doesnt_wait_long_while_nobody_answers_until_the_server_seems_gone() {
        for reason in [
            "couldn't reach 10.0.0.1:7700: timed out",
            "couldn't reach chat.example.com: TypeError: Failed to fetch",
            "couldn't resolve example.com:7700: no such host",
            "none of example.com's SRV targets resolved",
            "example.com:7700 has no addresses",
        ] {
            let waits = waits(reason, 0, 4_000, 2);
            for &(now, wait) in &waits[1..] {
                let most = if now < UNANSWERED_FOR_MS { UNANSWERED_MS } else { 60_000 };
                assert!(wait <= most, "{now}: {wait}");
                assert!(wait == 5_000 || wait >= UNANSWERED_MS * 3 / 4, "{now}: {wait}");
            }
            assert!(waits.iter().rev().take(20).all(|&(_, wait)| wait == 60_000), "{waits:?}");
        }
        // Not the same moment for everyone.
        let third: std::collections::HashSet<i64> =
            (0..20).map(|ms| waits("couldn't reach host: timed out", ms, 4_000, 1)[3].1).collect();
        assert!(third.len() > 15, "{third:?}");
        // One that answers is left alone as before.
        for reason in [
            "rejected: server is full",
            "couldn't reach 10.0.0.1:7700: aborted by peer: refused",
            "couldn't reach chat.example.com: https://chat.example.com/api/info answered 502",
            "couldn't reach chat.example.com: https://chat.example.com/api/info answered 429",
        ] {
            assert!(waits(reason, 0, 100, 1)[5..].iter().all(|&(_, wait)| wait == 60_000), "{reason}");
        }
        // A clock that's set back a day.
        let mut r = Retry::default();
        (0..4).for_each(|n| r.ended("couldn't reach host: timed out", 86_400_000 + n));
        r.ended("couldn't reach host: timed out", 0);
        assert_eq!(r.at, Some(30_000));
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
