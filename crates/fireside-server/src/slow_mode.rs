//! Slow mode and the text flood limit, kept in memory so refusing a message never touches the
//! database.
//!
//! Both are keyed by identity UID rather than by session, so reconnecting doesn't reset them.
//! After a restart the last-post times are gone; the first message each identity sends in a slow
//! channel looks its previous one (or command) up in the database instead (see [`Verdict::Lookup`]).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

use fireside_proto::slow_mode::MAX_SLOW_MODE_SECS;
use fireside_proto::{Channel, ChannelId, TextLimit};

/// Messages an identity can send in a burst, across all channels.
const FLOOD_BURST: f64 = 10.0;
/// Sustained rate after a burst, messages per second.
const FLOOD_REFILL_PER_SEC: f64 = 1.0;
/// Below this many remembered identities nothing is swept.
const SWEEP_FLOOR: usize = 1024;

/// The flood limit and the channel's slow mode for `uid` posting in `channel` now, checked in
/// memory (the database only on a first post since startup). `None` means go ahead, and the
/// post has been recorded; otherwise how long to wait and which limit it hit. `exempt` is the
/// Bypass slow mode permission.
pub async fn check(
    ctx: &crate::Ctx,
    uid: &str,
    channel: ChannelId,
    exempt: bool,
) -> anyhow::Result<Option<(u32, TextLimit)>> {
    let limits = &ctx.slow_mode;
    if let Err(wait) = limits.flood(uid, Instant::now()) {
        return Ok(Some((wait, TextLimit::Flood)));
    }
    let mut verdict = limits.try_send(uid, channel, exempt, crate::db::now_ms());
    if verdict == Verdict::Lookup {
        // First message here since the server started: a restart mustn't reset the wait.
        let last = ctx.db.last_message_at(channel, uid).await?;
        // The database keeps whole seconds; assume the end of that second.
        limits.seed(uid, channel, last.map(|secs| secs.saturating_mul(1000).saturating_add(999)));
        verdict = limits.try_send(uid, channel, exempt, crate::db::now_ms());
    }
    Ok(match verdict {
        Verdict::Wait(ms) => Some((ms, TextLimit::SlowMode)),
        Verdict::Send | Verdict::Lookup => None,
    })
}

/// What to do with a text message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Store it. The send has been recorded.
    Send,
    /// Refuse it; the identity may post again in this many milliseconds.
    Wait(u32),
    /// Slow mode is on and nothing is known about this identity's last post here (the server
    /// restarted). Look it up, pass it to [`SlowMode::seed`], and ask again.
    Lookup,
}

/// Token bucket for one identity's text messages.
struct Bucket {
    tokens: f64,
    last: Instant,
}

impl Bucket {
    fn full(now: Instant) -> Self {
        Self { tokens: FLOOD_BURST, last: now }
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + elapsed * FLOOD_REFILL_PER_SEC).min(FLOOD_BURST);
    }

    /// Takes a token, or says how many milliseconds until one is there.
    fn take(&mut self, now: Instant) -> Result<(), u32> {
        self.refill(now);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            Ok(())
        } else {
            Err(((1.0 - self.tokens) / FLOOD_REFILL_PER_SEC * 1000.0).ceil() as u32)
        }
    }
}

#[derive(Default)]
struct Inner {
    /// Slow mode interval of every channel, in seconds (`0` is off). Nothing is recorded for one
    /// missing here.
    intervals: HashMap<ChannelId, u32>,
    /// When each identity last posted in each channel, Unix milliseconds. `i64::MIN` means
    /// "looked it up: never".
    last: HashMap<String, HashMap<ChannelId, i64>>,
    buckets: HashMap<String, Bucket>,
    /// Sweep when `last` or `buckets` grows past this.
    sweep_at: usize,
}

#[derive(Default)]
pub struct SlowMode {
    // A std mutex: every critical section is short and never awaits.
    inner: Mutex<Inner>,
}

impl SlowMode {
    /// Takes the intervals from the channel list. Call it at startup and whenever channels
    /// change.
    pub fn set_channels(&self, channels: &[Channel]) {
        let mut inner = self.inner.lock().unwrap();
        inner.intervals = channels.iter().map(|c| (c.id, fireside_proto::slow_mode::clamp(c.slow_mode_secs))).collect();
        // Forget deleted channels.
        let Inner { intervals, last, .. } = &mut *inner;
        for per_channel in last.values_mut() {
            per_channel.retain(|id, _| intervals.contains_key(id));
        }
        last.retain(|_, per_channel| !per_channel.is_empty());
    }

    /// The flood limit, for any text message in any channel. `Err` holds the wait in
    /// milliseconds.
    pub fn flood(&self, uid: &str, now: Instant) -> Result<(), u32> {
        let mut inner = self.inner.lock().unwrap();
        if let Some(bucket) = inner.buckets.get_mut(uid) {
            return bucket.take(now);
        }
        let mut bucket = Bucket::full(now);
        let taken = bucket.take(now);
        inner.buckets.insert(uid.to_owned(), bucket);
        inner.maybe_sweep(now, crate::db::now() * 1000);
        taken
    }

    /// Checks slow mode for `uid` posting in `channel` at `now_ms` (Unix milliseconds), and
    /// records the post if it may go ahead. `exempt` (Bypass slow mode) skips the wait.
    pub fn try_send(&self, uid: &str, channel: ChannelId, exempt: bool, now_ms: i64) -> Verdict {
        let mut inner = self.inner.lock().unwrap();
        let Some(&interval) = inner.intervals.get(&channel) else {
            // No such channel: the caller refuses it. Nothing to remember.
            return Verdict::Send;
        };
        let interval_ms = interval as i64 * 1000;
        let previous = inner.last.get(uid).and_then(|m| m.get(&channel)).copied();
        if !exempt && interval > 0 {
            let Some(previous) = previous else { return Verdict::Lookup };
            // A clock that went backwards counts as "just now", never as a longer wait.
            let elapsed = now_ms.saturating_sub(previous.min(now_ms));
            if elapsed < interval_ms {
                return Verdict::Wait((interval_ms - elapsed) as u32);
            }
        }
        // Recorded for everyone, so turning slow mode on applies to whoever just posted.
        match inner.last.get_mut(uid) {
            Some(per_channel) => {
                per_channel.insert(channel, now_ms);
            }
            None => {
                inner.last.insert(uid.to_owned(), HashMap::from([(channel, now_ms)]));
                inner.maybe_sweep(Instant::now(), now_ms);
            }
        }
        Verdict::Send
    }

    /// Fills in what the database says about `uid`'s last post in `channel` (Unix milliseconds,
    /// `None` for never), after [`Verdict::Lookup`]. Never overwrites a newer record.
    pub fn seed(&self, uid: &str, channel: ChannelId, last_ms: Option<i64>) {
        let mut inner = self.inner.lock().unwrap();
        if !inner.intervals.contains_key(&channel) {
            return;
        }
        let at = last_ms.unwrap_or(i64::MIN);
        let slot = inner.last.entry(uid.to_owned()).or_default().entry(channel).or_insert(at);
        *slot = (*slot).max(at);
    }

    /// Forgets `uid`'s last post in `channel`, as it couldn't be stored. The next one looks up the
    /// one before.
    pub fn forget(&self, uid: &str, channel: ChannelId) {
        if let Some(per_channel) = self.inner.lock().unwrap().last.get_mut(uid) {
            per_channel.remove(&channel);
        }
    }

    #[cfg(test)]
    fn remembered(&self) -> (usize, usize) {
        let inner = self.inner.lock().unwrap();
        (inner.last.values().map(HashMap::len).sum(), inner.buckets.len())
    }
}

impl Inner {
    /// Drops what can't matter any more: posts older than the longest interval, and buckets that
    /// have refilled. Runs when either map doubles, so it's cheap on average.
    fn maybe_sweep(&mut self, now: Instant, now_ms: i64) {
        if self.last.len().max(self.buckets.len()) < self.sweep_at.max(SWEEP_FLOOR) {
            return;
        }
        let horizon = now_ms.saturating_sub(MAX_SLOW_MODE_SECS as i64 * 1000);
        for per_channel in self.last.values_mut() {
            per_channel.retain(|_, at| *at > horizon);
        }
        self.last.retain(|_, per_channel| !per_channel.is_empty());
        self.buckets.retain(|_, bucket| {
            bucket.refill(now);
            bucket.tokens < FLOOD_BURST
        });
        self.sweep_at = self.last.len().max(self.buckets.len()) * 2;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use fireside_proto::{ChannelKind, VoiceSettings};

    use super::*;

    fn channel(id: ChannelId, kind: ChannelKind, slow_mode_secs: u32) -> Channel {
        Channel {
            id,
            name: format!("c{id}"),
            kind,
            position: 0,
            voice: VoiceSettings::default(),
            topic: String::new(),
            category: None,
            slow_mode_secs,
            overwrites: Vec::new(),
        }
    }

    /// `general` (1) has a 10 second slow mode, `random` (2) has none, 3 is a voice channel.
    fn slow() -> SlowMode {
        let s = SlowMode::default();
        s.set_channels(&[
            channel(1, ChannelKind::Text, 10),
            channel(2, ChannelKind::Text, 0),
            channel(3, ChannelKind::Voice, 0),
        ]);
        s
    }

    const T: i64 = 1_700_000_000_000;

    /// Sends as if the database knew nothing, which is what a fresh server sees.
    fn send(s: &SlowMode, uid: &str, channel: ChannelId, admin: bool, now: i64) -> Verdict {
        match s.try_send(uid, channel, admin, now) {
            Verdict::Lookup => {
                s.seed(uid, channel, None);
                s.try_send(uid, channel, admin, now)
            }
            v => v,
        }
    }

    #[test]
    fn one_message_per_interval_per_identity() {
        let s = slow();
        assert_eq!(send(&s, "alice", 1, false, T), Verdict::Send);
        assert_eq!(send(&s, "alice", 1, false, T + 1), Verdict::Wait(9_999));
        assert_eq!(send(&s, "alice", 1, false, T + 7_500), Verdict::Wait(2_500));
        // Someone else, and another channel, aren't affected.
        assert_eq!(send(&s, "bob", 1, false, T + 1), Verdict::Send);
        assert_eq!(send(&s, "alice", 2, false, T + 1), Verdict::Send);
        assert_eq!(send(&s, "alice", 2, false, T + 2), Verdict::Send);
        // The wait runs from the last accepted message, not the refused ones.
        assert_eq!(send(&s, "alice", 1, false, T + 10_000), Verdict::Send);
        assert_eq!(send(&s, "alice", 1, false, T + 10_001), Verdict::Wait(9_999));
    }

    #[test]
    fn admins_are_exempt() {
        let s = slow();
        for i in 0..5 {
            assert_eq!(send(&s, "admin", 1, true, T + i), Verdict::Send);
        }
        // Their posts still count if they lose the group.
        assert_eq!(send(&s, "admin", 1, false, T + 5), Verdict::Wait(9_999));
    }

    #[test]
    fn keyed_by_identity_so_reconnecting_changes_nothing() {
        // Sessions don't appear anywhere: a new connection from the same UID shares the record.
        let s = slow();
        assert_eq!(send(&s, "alice", 1, false, T), Verdict::Send);
        assert_eq!(s.try_send("alice", 1, false, T + 3_000), Verdict::Wait(7_000));
    }

    #[test]
    fn restarts_look_up_the_last_post() {
        let s = slow();
        // Nothing in memory: the caller has to ask the database.
        assert_eq!(s.try_send("alice", 1, false, T), Verdict::Lookup);
        s.seed("alice", 1, Some(T - 4_000));
        assert_eq!(s.try_send("alice", 1, false, T), Verdict::Wait(6_000));
        // A lookup never rolls back something newer.
        s.seed("alice", 1, Some(T - 60_000));
        assert_eq!(s.try_send("alice", 1, false, T), Verdict::Wait(6_000));
        // Channels without slow mode never need the database.
        assert_eq!(s.try_send("carol", 2, false, T), Verdict::Send);
    }

    #[test]
    fn rejections_change_nothing() {
        let s = slow();
        assert_eq!(send(&s, "alice", 1, false, T), Verdict::Send);
        for i in 1..1000 {
            assert!(matches!(s.try_send("alice", 1, false, T + i), Verdict::Wait(_)));
        }
        assert_eq!(s.remembered().0, 1);
        assert_eq!(s.try_send("alice", 1, false, T + 10_000), Verdict::Send);
    }

    #[test]
    fn intervals_are_clamped_and_follow_channel_changes() {
        let s = SlowMode::default();
        s.set_channels(&[channel(1, ChannelKind::Text, u32::MAX)]);
        assert_eq!(send(&s, "alice", 1, false, T), Verdict::Send);
        assert_eq!(send(&s, "alice", 1, false, T), Verdict::Wait(MAX_SLOW_MODE_SECS * 1000));
        // Turning it off lets the next message through at once.
        s.set_channels(&[channel(1, ChannelKind::Text, 0)]);
        assert_eq!(send(&s, "alice", 1, false, T + 1), Verdict::Send);
    }

    #[test]
    fn unknown_channels_leave_no_trace() {
        let s = slow();
        // The caller refuses these after checking the database; memory mustn't grow meanwhile.
        for id in [99, -1, i64::MAX] {
            assert_eq!(s.try_send("mallory", id, false, T), Verdict::Send);
            s.seed("mallory", id, Some(T));
        }
        assert_eq!(s.remembered().0, 0);
    }

    #[test]
    fn a_clock_going_backwards_never_lengthens_the_wait() {
        let s = slow();
        assert_eq!(send(&s, "alice", 1, false, T), Verdict::Send);
        assert_eq!(send(&s, "alice", 1, false, T - 60_000), Verdict::Wait(10_000));
    }

    #[test]
    fn flood_limit_allows_a_burst_then_one_a_second() {
        let s = SlowMode::default();
        let start = Instant::now();
        for _ in 0..FLOOD_BURST as usize {
            assert_eq!(s.flood("alice", start), Ok(()));
        }
        assert_eq!(s.flood("alice", start), Err(1000));
        assert_eq!(s.flood("alice", start + Duration::from_millis(400)), Err(600));
        assert_eq!(s.flood("alice", start + Duration::from_millis(1000)), Ok(()));
        // Per identity.
        assert_eq!(s.flood("bob", start), Ok(()));
    }

    #[test]
    fn deleted_channels_are_forgotten() {
        let s = slow();
        assert_eq!(send(&s, "alice", 1, false, T), Verdict::Send);
        s.set_channels(&[channel(2, ChannelKind::Text, 0)]);
        assert_eq!(s.remembered().0, 0);
    }

    #[test]
    fn sweeping_keeps_recent_posts() {
        let s = SlowMode::default();
        s.set_channels(&[channel(1, ChannelKind::Text, 0)]);
        let old = T - MAX_SLOW_MODE_SECS as i64 * 1000 - 1;
        for i in 0..SWEEP_FLOOR - 1 {
            s.try_send(&format!("old{i}"), 1, false, old);
        }
        assert_eq!(s.remembered().0, SWEEP_FLOOR - 1);
        // The next new identity takes it to the floor, which sweeps.
        s.try_send("recent", 1, false, T);
        assert_eq!(s.remembered().0, 1);
    }
}
