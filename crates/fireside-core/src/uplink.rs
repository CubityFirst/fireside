//! How much video one connection can upload without delaying the voice that shares it.
//!
//! A router queues what the uplink can't take yet, and voice waits in that queue behind the video.
//! So every stream on a connection asks one [`Uplink`] two things before it encodes a frame:
//!
//! - **May I send now?** ([`Uplink::ready`]) Not while its oldest frame is overdue. That caps the
//!   queue at once, at the cost of frames.
//! - **At what bitrate?** ([`Uplink::bitrate`]) Twice a second the uplink looks at how it went. A
//!   queue that never emptied, or frames held back again and again, means too much is being sent:
//!   the budget drops just below what got through. Once that has gone well for a while it creeps
//!   up again, waiting longer each time it turns out too much, so quality doesn't swing.
//!
//! The streams split the budget in proportion to what each would use alone, so none starves
//! another. What one leaves unused of its part (a still screen, most of it) is lent to the others,
//! and taken back as it uses more. Both go gradually, so a burst doesn't upset the rest. Only a
//! budget that's being used can grow: an idle uplink says nothing about its speed.
//!
//! The queue is how far the round trip is above its recent best. That also rises when the route
//! changes, or when something else fills the line. So if a queue lasts although less is sent, the
//! streams pause for a moment. Either that empties the line, or the round trip stays long with
//! nothing on it: then the queue isn't ours, the budget goes back to what it was, and the longer
//! round trip is the new normal.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// How often the budget is reconsidered.
const WINDOW: Duration = Duration::from_millis(500);
/// A queue this long is delaying voice.
const QUEUE_HIGH: Duration = Duration::from_millis(30);
/// A queue below this is just frames passing through.
const QUEUE_LOW: Duration = Duration::from_millis(15);
/// One this long is no accident.
const QUEUE_LONG: Duration = Duration::from_millis(100);
/// With a queue, a frame is overdue this long after an empty line would have delivered it.
const GATE: Duration = Duration::from_millis(60);
/// Without one, frames only wait for the transport, which lets voice past: this long is fine.
const GATE_NO_QUEUE: Duration = Duration::from_millis(200);
/// How long the best round trip counts, at least (and at most twice this).
const BASE_WINDOW: Duration = Duration::from_secs(10);
/// The budget after a queue, as a part of what got through: the rest drains the queue.
const BACK_OFF: f64 = 0.85;
/// The most one window can take off: what got through is measured roughly.
const MAX_CUT: f64 = 0.7;
/// Growth per window.
const GROWTH: f64 = 1.03;
/// Windows without trouble before the budget grows: at first, and at most.
const HOLD: (u32, u32) = (4, 32);
/// Frames in a window before those held back say anything about the uplink. Fewer come from an
/// encoder that can't keep up (a busy computer), not from a full line.
const ENOUGH: u32 = 5;
/// How far one window moves the measure of a stream's use: when it uses more of its part, and less.
const USE: (f64, f64) = (0.4, 0.1);
/// Windows a queue lasts before the streams pause to see whether it's theirs, and how often at most.
const PATIENCE: u32 = 3;
const PAUSE_EVERY: Duration = Duration::from_secs(10);
/// With the line empty, the round trip (an average) has settled once this passes without it falling
/// clearly, although it was measured this often: one late answer still tells of the full line.
const SETTLED: Duration = Duration::from_millis(500);
const MEASURED: u32 = 5;

/// The lowest useful bitrate for a stream that would use `wanted`: softer than this, a lower
/// frame rate is better.
fn floor(wanted: u32) -> u32 {
    (wanted / 6).max(150_000).min(wanted)
}

#[derive(Debug)]
struct Stream {
    /// What it would use alone. 0 until it has encoded something.
    wanted: u32,
    /// Bytes sent in this window.
    sent: u64,
    /// Whether it was held back in this window.
    blocked: bool,
    /// How much of its part it uses, 0 to 1, over the last few seconds.
    used: f64,
}

/// A queue that hasn't gone yet.
#[derive(Debug, Clone, Copy)]
struct Queue {
    /// How long it was in the last window, and on average in the worst one.
    last: Duration,
    longest: Duration,
    windows: u32,
    /// The budget before it was cut for this queue.
    budget: Option<f64>,
}

/// The streams are pausing, and the line is empty.
#[derive(Debug, Clone, Copy)]
struct Empty {
    /// Since when, or since the round trip last fell clearly, and what it was then.
    since: Instant,
    was: Duration,
    /// The round trip last seen, and how often it has changed: it was measured again.
    last: Duration,
    measured: u32,
}

/// The upload side of one connection, shared by the video streams on it.
#[derive(Debug)]
pub(crate) struct Uplink {
    /// By the number each got from [`Self::join`].
    streams: HashMap<u32, Stream>,
    joined: u32,
    /// Bits per second for all streams together. `None` until there has been a queue.
    budget: Option<f64>,

    /// Lowest round trip in this [`BASE_WINDOW`] and the one before.
    base: [Duration; 2],
    base_since: Instant,

    window_since: Instant,
    /// Lowest round trip in this window, and all of them added up.
    lowest: Duration,
    total: Duration,
    /// Frames that wanted to go in this window, and how many were held back.
    asked: u32,
    held: u32,
    /// Frames on their way, since when the line has been working on them (a round trip after the
    /// first was sent: an empty line needs that long too), and for how long in this window.
    in_flight: u32,
    busy_since: Instant,
    busy: Duration,
    acked: u64,
    /// `acked` and `busy` of the window before.
    before: (u64, Duration),

    /// Whether many frames were held back in the window before.
    was_held: bool,
    /// Good windows since the budget was last cut, and how many it takes to grow.
    good: u32,
    hold: u32,
    /// The budget when it was last cut, and whether it has grown since.
    ceiling: f64,
    grew: bool,
    queue: Option<Queue>,
    /// Nothing is sent while this is set.
    pause: Option<Option<Empty>>,
    paused_at: Option<Instant>,
}

impl Uplink {
    pub fn new(now: Instant) -> Self {
        Self {
            streams: HashMap::new(),
            joined: 0,
            budget: None,
            base: [Duration::MAX; 2],
            base_since: now,
            window_since: now,
            lowest: Duration::MAX,
            total: Duration::ZERO,
            asked: 0,
            held: 0,
            in_flight: 0,
            busy_since: now,
            busy: Duration::ZERO,
            acked: 0,
            before: (0, Duration::ZERO),
            was_held: false,
            good: 0,
            hold: HOLD.0,
            ceiling: 0.0,
            grew: false,
            queue: None,
            pause: None,
            paused_at: None,
        }
    }

    /// Adds a stream. Returns what to call it here: not its stream id, as the one before it on that id
    /// may still be ending.
    pub fn join(&mut self) -> u32 {
        let stream = self.joined;
        self.joined += 1;
        self.streams.insert(stream, Stream { wanted: 0, sent: 0, blocked: false, used: 1.0 });
        stream
    }

    pub fn leave(&mut self, stream: u32) {
        self.streams.remove(&stream);
    }

    #[cfg(test)]
    pub fn streams(&self) -> usize {
        self.streams.len()
    }

    /// Whether `stream` may send a frame, given the connection's round trip and how long ago its
    /// oldest frame still on its way was sent.
    pub fn ready(&mut self, stream: u32, rtt: Duration, oldest: Option<Duration>, now: Instant) -> bool {
        // First: the best round trip mustn't run out while waiting for the line to get back to it.
        if self.paused(rtt, now) {
            return false;
        }
        if now.duration_since(self.base_since) >= BASE_WINDOW {
            self.base = [Duration::MAX, self.base[0]];
            self.base_since = now;
        }
        self.base[0] = self.base[0].min(rtt);
        self.lowest = self.lowest.min(rtt);
        self.total += rtt;
        let gate =
            if rtt.saturating_sub(self.base()) > QUEUE_LOW { self.base() + GATE } else { GATE_NO_QUEUE.max(rtt * 2) };
        let ready = oldest.is_none_or(|age| age < gate);
        self.asked += 1;
        self.held += u32::from(!ready);
        if let Some(s) = self.streams.get_mut(&stream) {
            s.blocked |= !ready;
        }
        if now.duration_since(self.window_since) >= WINDOW {
            self.review(now);
        }
        ready
    }

    /// The bitrate for `stream`, which would use `wanted` alone.
    pub fn bitrate(&mut self, stream: u32, wanted: u32) -> u32 {
        if let Some(s) = self.streams.get_mut(&stream) {
            s.wanted = wanted;
        }
        self.share(stream, wanted)
    }

    pub fn sent(&mut self, stream: u32, bytes: usize, now: Instant) {
        if let Some(s) = self.streams.get_mut(&stream) {
            s.sent += bytes as u64;
        }
        if self.in_flight == 0 {
            self.busy_since = now + self.base().min(WINDOW);
        }
        // Let through before the pause, and encoded since: the line isn't empty after all.
        if self.pause.is_some() {
            self.pause = Some(None);
        }
        self.in_flight += 1;
    }

    /// A frame reached the server, or was given up on (`bytes` 0).
    pub fn done(&mut self, bytes: usize, now: Instant) {
        self.acked += bytes as u64;
        self.in_flight = self.in_flight.saturating_sub(1);
        if self.in_flight == 0 {
            self.busy += now.saturating_duration_since(self.busy_since);
        }
    }

    /// Whether the line is empty on purpose, to measure it. Something tiny must be sent for that, as
    /// there may be no voice.
    pub fn measuring(&self) -> bool {
        self.pause.is_some() && self.in_flight == 0
    }

    /// Whether the streams are still pausing. Ends the pause when it has told whose the queue is.
    fn paused(&mut self, rtt: Duration, now: Instant) -> bool {
        let Some(empty) = self.pause else { return false };
        let queue = rtt.saturating_sub(self.base());
        if queue > QUEUE_LOW {
            if self.in_flight > 0 {
                return true;
            }
            let start = Empty { since: now, was: rtt, last: rtt, measured: 0 };
            let mut empty = empty.unwrap_or(start);
            empty.measured += u32::from(rtt != empty.last);
            empty.last = rtt;
            let fell = empty.was.saturating_sub(rtt);
            // A long queue takes a while to empty (of voice, by now), but keeps getting shorter.
            let falling = fell > queue / 4 || fell > Duration::from_millis(100);
            self.pause = Some(Some(if falling { start } else { empty }));
            let (settled, known) = (now.duration_since(empty.since), empty.measured >= MEASURED);
            // Give what was sent into the empty line time to come back.
            if falling || settled < SETTLED || (!known && settled < SETTLED + rtt) {
                return true;
            }
            if known {
                self.base = [rtt; 2];
                self.base_since = now;
                // Unless most of it went as less was sent: that part was ours.
                if let Some(q) = self.queue.filter(|q| q.longest <= queue * 2) {
                    self.budget = q.budget;
                }
            }
        }
        // Start over with a fresh window.
        self.pause = None;
        self.queue = None;
        self.window_since = now;
        (self.lowest, self.total) = (Duration::MAX, Duration::ZERO);
        (self.asked, self.held, self.was_held) = (0, 0, false);
        (self.acked, self.busy, self.before) = (0, Duration::ZERO, (0, Duration::ZERO));
        self.streams.values_mut().for_each(|s| s.sent = 0);
        false
    }

    fn base(&self) -> Duration {
        self.base[0].min(self.base[1])
    }

    /// `stream`'s part of the budget: what it wants, scaled down by what the others want and use.
    fn share(&self, stream: u32, wanted: u32) -> u32 {
        let Some(budget) = self.budget else { return wanted };
        let others: f64 =
            self.streams.iter().filter(|(id, _)| **id != stream).map(|(_, s)| f64::from(s.wanted) * s.used).sum();
        let part = (budget / (others + f64::from(wanted)).max(1.0)).min(1.0);
        ((f64::from(wanted) * part) as u32).max(floor(wanted))
    }

    /// Ends a window: decides whether the budget changes.
    fn review(&mut self, now: Instant) {
        let secs = now.duration_since(self.window_since).as_secs_f64();
        self.window_since = now;
        if self.in_flight > 0 {
            self.busy += now.saturating_duration_since(self.busy_since);
            self.busy_since = self.busy_since.max(now);
        }
        let queue = std::mem::replace(&mut self.lowest, Duration::MAX).saturating_sub(self.base());
        let average = (std::mem::take(&mut self.total) / self.asked.max(1)).saturating_sub(self.base());
        // One big frame makes a queue too, but it doesn't last.
        let queued = queue > QUEUE_LOW && average > QUEUE_HIGH;
        let got = (std::mem::take(&mut self.acked), std::mem::take(&mut self.busy));
        let busy = (got.1 + self.before.1).as_secs_f64();
        // Next to no time means there's no telling: nothing to cut for.
        let through = if busy > 0.001 { (got.0 + self.before.0) as f64 * 8.0 / busy } else { f64::INFINITY };
        self.before = got;
        let held = self.asked >= ENOUGH && self.held * 3 >= self.asked;
        (self.asked, self.held) = (0, 0);
        let long_held = std::mem::replace(&mut self.was_held, held) && held;

        let targets: HashMap<u32, u32> = self.streams.iter().map(|(&id, s)| (id, self.share(id, s.wanted))).collect();
        let (mut sent, mut wanted, mut expected) = (0.0, 0.0, 0.0);
        // Whether a stream is really sending, and whether one could use more than its part.
        let (mut pushing, mut short) = (false, false);
        for (id, s) in self.streams.iter_mut().filter(|(_, s)| s.wanted > 0) {
            let rate = std::mem::take(&mut s.sent) as f64 * 8.0 / secs;
            let aim = f64::from(targets[id]);
            // Encoders stay a little below their aim.
            let used = (rate / aim * 1.25).min(1.0);
            if used > s.used {
                s.used += (used - s.used) * USE.0;
            } else if !s.blocked {
                s.used += (used - s.used) * USE.1;
            }
            s.blocked = false;
            pushing |= rate > aim / 2.0;
            short |= rate > aim * 0.7 && targets[id] < s.wanted;
            sent += rate;
            wanted += f64::from(s.wanted);
            expected += aim * s.used;
        }
        if wanted == 0.0 {
            return;
        }
        // The budgets that would just give every stream what it wants, and its minimum. Outside
        // them a change does nothing. (More than is sent, as streams lend what they don't use.)
        let in_use: f64 = self.streams.values().map(|s| f64::from(s.wanted) * s.used).sum();
        let (mut enough, mut lowest) = (0.0f64, f64::INFINITY);
        for s in self.streams.values().filter(|s| s.wanted > 0) {
            let one = f64::from(s.wanted);
            let all = in_use + one * (1.0 - s.used);
            enough = enough.max(all);
            lowest = lowest.min(all * f64::from(floor(s.wanted)) / one);
        }

        // A queue while hardly sending isn't from these streams.
        if (queued && (held || pushing)) || long_held {
            self.good = 0;
            let new = self.queue.is_none();
            let mut q = self.queue.unwrap_or(Queue {
                last: Duration::ZERO,
                longest: Duration::ZERO,
                windows: 0,
                budget: self.budget,
            });
            let shrinking = queue + Duration::from_millis(20) < q.last;
            q.last = queue;
            q.longest = q.longest.max(average);
            q.windows += 1;
            self.queue = Some(q);
            if queued && q.windows >= PATIENCE && self.paused_at.is_none_or(|t| now.duration_since(t) >= PAUSE_EVERY) {
                self.pause = Some(None);
                self.paused_at = Some(now);
                return;
            }
            // The first sign of one can be a stall (a busy computer), and holding frames back has
            // capped it. Wait for a second, unless it's long or came from trying a higher budget.
            let tried = self.budget.is_some() && self.grew;
            if new && !held && !tried && queue < QUEUE_LONG {
                return;
            }
            // Going already: let it.
            if shrinking {
                return;
            }
            let from = self.budget.unwrap_or(enough).min(enough);
            if std::mem::take(&mut self.grew) {
                // Growing found the limit again: wait longer before the next try, unless it had
                // moved up.
                self.hold = if from < self.ceiling * 1.1 { (self.hold * 2).min(HOLD.1) } else { HOLD.0 };
            }
            if new {
                self.ceiling = from;
            }
            let part = (through * BACK_OFF / expected.max(1.0)).clamp(MAX_CUT, 1.0);
            self.budget = Some((from * part).max(lowest));
            return;
        }
        if queue > QUEUE_LOW || held {
            return;
        }
        self.queue = None;
        let Some(budget) = self.budget else { return };
        // Not used, or enough for every stream that's in use: no telling what else would fit.
        if sent < expected * 0.7 || !short {
            return;
        }
        self.good += 1;
        if self.good > self.hold {
            self.grew = true;
            let budget = budget * GROWTH;
            self.budget = (budget < wanted).then_some(budget);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cmp::Reverse;
    use std::collections::{BinaryHeap, VecDeque};

    use super::*;

    const SCREEN: u32 = 4_350_000;
    const CAMERA: u32 = 1_930_000;

    /// One stream in a [`Sim`]: 30 frames a second, each as big as its bitrate allows.
    struct Sender {
        wanted: u32,
        /// How much of its bitrate it uses: 0 for a still picture.
        use_: f64,
        target: u32,
        sent: u32,
        /// Frames until the next keyframe.
        to_key: u32,
        frames: VecDeque<(Duration, Duration)>,
    }

    /// Streams sharing an uplink with a bottomless queue.
    struct Sim {
        uplink: Uplink,
        start: Instant,
        now: Duration,
        /// Bits per second, and the round trip without a queue.
        speed: f64,
        rtt: Duration,
        smoothed: Duration,
        /// Extra round trip that has nothing to do with these streams.
        elsewhere: Duration,
        /// Every how many frames one gets encoded: more than 1 on a busy computer.
        every: u64,
        /// Up to this much is added to each round trip, at random.
        jitter: Duration,
        /// Every this often, round trips are 80 ms longer for as long as the second: a busy computer.
        stalls: Option<(Duration, Duration)>,
        /// When the link has sent everything given to it.
        free: Duration,
        /// Round trips to be measured, and frames to be acknowledged, by time.
        acks: BinaryHeap<Reverse<(Duration, Duration, usize)>>,
        streams: Vec<Sender>,
        seed: u32,
        /// Whether voice is sent. Without it only video measures the round trip...
        talking: bool,
        /// ...and what's sent for it during a pause, if that arrives.
        measures: bool,
        /// How long voice waited, every 20 ms.
        waits: Vec<Duration>,
        /// Every bitrate the first stream was given.
        rates: Vec<u32>,
    }

    impl Sim {
        fn new(speed: f64, rtt_ms: u64, wanted: &[u32]) -> Self {
            let start = Instant::now();
            let rtt = Duration::from_millis(rtt_ms);
            let mut sim = Self {
                uplink: Uplink::new(start),
                start,
                now: Duration::ZERO,
                speed,
                rtt,
                smoothed: rtt,
                elsewhere: Duration::ZERO,
                every: 1,
                jitter: Duration::ZERO,
                stalls: None,
                free: Duration::ZERO,
                acks: BinaryHeap::new(),
                streams: Vec::new(),
                seed: 1,
                talking: true,
                measures: true,
                waits: Vec::new(),
                rates: Vec::new(),
            };
            wanted.iter().for_each(|&w| sim.add(w));
            sim
        }

        fn add(&mut self, wanted: u32) {
            self.uplink.join();
            self.streams.push(Sender {
                wanted,
                use_: 1.0,
                target: wanted,
                sent: 0,
                to_key: 0,
                frames: VecDeque::new(),
            });
        }

        /// Runs for `secs`, starting the counts afresh.
        fn run(&mut self, secs: u64) -> &mut Self {
            self.waits.clear();
            self.rates.clear();
            self.streams.iter_mut().for_each(|s| s.sent = 0);
            for _ in 0..secs * 1000 {
                self.now += Duration::from_millis(1);
                self.step();
            }
            self
        }

        fn step(&mut self) {
            let (now, at) = (self.now, self.start + self.now);
            while self.acks.peek().is_some_and(|Reverse((t, ..))| *t <= now) {
                let Reverse((_, sample, bytes)) = self.acks.pop().unwrap();
                self.smoothed = (self.smoothed * 7 + sample) / 8;
                if bytes > 0 {
                    self.uplink.done(bytes, at);
                }
            }
            let ms = now.as_millis() as u64;
            if ms.is_multiple_of(20) {
                self.waits.push(self.free.saturating_sub(now));
                // Voice measures the round trip too.
                if self.talking {
                    self.send(200, false);
                }
            }
            for i in 0..self.streams.len() {
                // Not all on the same millisecond.
                if !(ms + i as u64 * 7).is_multiple_of(33 * self.every) || self.streams[i].use_ == 0.0 {
                    continue;
                }
                let s = &mut self.streams[i];
                while s.frames.front().is_some_and(|(_, done)| *done <= now) {
                    s.frames.pop_front();
                }
                let oldest = s.frames.front().map(|(sent, _)| now - *sent);
                if !self.uplink.ready(i as u32, self.smoothed, oldest, at) {
                    if self.uplink.measuring() && self.measures {
                        self.send(40, false);
                    }
                    continue;
                }
                s.target = self.uplink.bitrate(i as u32, s.wanted);
                if i == 0 {
                    self.rates.push(s.target);
                }
                // Frames vary by a third either way, and every 300th is a big keyframe.
                self.seed = self.seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let vary = 0.67 + f64::from(self.seed >> 16) / 65536.0 * 0.66;
                let key = if s.to_key == 0 { 5.0 } else { 1.0 };
                s.to_key = if s.to_key == 0 { 299 } else { s.to_key - 1 };
                let bytes = (f64::from(s.target) / 8.0 / 30.0 * s.use_ * vary * key) as usize;
                s.sent += 1;
                self.uplink.sent(i as u32, bytes, at);
                let done = self.send(bytes, true);
                self.streams[i].frames.push_back((now, done));
            }
        }

        /// Puts `bytes` on the link in packets. Returns when the last is acknowledged.
        fn send(&mut self, bytes: usize, frame: bool) -> Duration {
            let mut left = bytes.max(1);
            loop {
                let packet = left.min(1200);
                left -= packet;
                self.free = self.free.max(self.now) + Duration::from_secs_f64(packet as f64 * 8.0 / self.speed);
                self.seed = self.seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let jitter = self.jitter * (self.seed >> 24) / 256;
                let stalled = self
                    .stalls
                    .is_some_and(|(every, long)| self.now.as_millis() % every.as_millis() < long.as_millis());
                let stall = Duration::from_millis(if stalled { 80 } else { 0 });
                let acked = self.free + self.rtt + self.elsewhere + jitter + stall;
                let last = if left == 0 && frame { bytes } else { 0 };
                self.acks.push(Reverse((acked, acked - self.now, last)));
                if left == 0 {
                    return acked;
                }
            }
        }

        fn wait_ms(&self, percentile: usize) -> u128 {
            let mut waits = self.waits.clone();
            waits.sort();
            waits[(waits.len() - 1) * percentile / 100].as_millis()
        }

        fn targets(&self) -> Vec<u32> {
            self.streams.iter().map(|s| s.target).collect()
        }
    }

    #[test]
    fn a_fast_uplink_changes_nothing() {
        for (speed, rtt) in [(8e6, 10), (8e6, 200), (20e6, 40), (100e6, 40)] {
            let mut sim = Sim::new(speed, rtt, &[SCREEN]);
            sim.run(60);
            assert!(sim.rates.iter().all(|&r| r == SCREEN), "{speed} bps, {rtt} ms: lowered");
            assert!(sim.streams[0].sent >= 1810, "{speed} bps, {rtt} ms: {} frames", sim.streams[0].sent);
        }
    }

    #[test]
    fn a_slow_uplink_gets_a_bitrate_that_fits() {
        for (speed, rtt) in [(4e6, 10), (4e6, 40), (4e6, 200), (2e6, 40), (1e6, 40)] {
            let mut sim = Sim::new(speed, rtt, &[SCREEN]);
            sim.run(10);
            sim.run(60);
            let what = format!("{speed} bps, {rtt} ms");
            assert!(sim.wait_ms(50) <= 25 && sim.wait_ms(95) <= 90, "{what}: {}/{}", sim.wait_ms(50), sim.wait_ms(95));
            assert!(sim.streams[0].sent >= 1700, "{what}: {} frames", sim.streams[0].sent);
            // It uses most of the link, and changes slowly but for the odd step down.
            let mean = sim.rates.iter().map(|&r| f64::from(r)).sum::<f64>() / sim.rates.len() as f64;
            assert!(mean > speed * 0.65, "{what}: {mean} on average");
            let downs = sim.rates.windows(2).filter(|r| r[1] < r[0]).count();
            assert!(downs <= 12, "{what}: lowered {downs} times in a minute");
        }
    }

    #[test]
    fn a_busy_computer_isnt_a_slow_uplink() {
        for every in [3, 10] {
            for jitter in [60, 100, 150] {
                let mut sim = Sim::new(20e6, 40, &[SCREEN]);
                sim.every = every;
                sim.run(5);
                sim.jitter = Duration::from_millis(jitter);
                sim.run(60);
                let lowest = sim.rates.iter().min().copied();
                assert_eq!(lowest, Some(SCREEN), "one frame in {every}, {jitter} ms of jitter");
            }
        }
    }

    #[test]
    fn a_nearly_still_screen_isnt_blamed_for_a_queue() {
        let mut sim = Sim::new(20e6, 40, &[SCREEN]);
        sim.streams[0].use_ = 0.05;
        sim.run(10);
        // Something else fills the line for a while.
        sim.elsewhere = Duration::from_millis(80);
        sim.run(5);
        sim.elsewhere = Duration::ZERO;
        sim.streams[0].use_ = 1.0;
        sim.run(5);
        assert_eq!(sim.rates.iter().min(), Some(&SCREEN));
    }

    #[test]
    fn streams_share_the_uplink_and_lend_what_they_dont_use() {
        let mut sim = Sim::new(4e6, 40, &[SCREEN, CAMERA, CAMERA]);
        sim.run(30);
        let shared = sim.targets();
        assert!(shared.iter().sum::<u32>() < 4_600_000, "{shared:?}");
        // The same part of what each wants, and none left behind.
        for (s, target) in sim.streams.iter().zip(&shared) {
            let part = f64::from(*target) / f64::from(s.wanted);
            assert!((part - f64::from(shared[0]) / f64::from(SCREEN)).abs() < 0.05, "{shared:?}");
            assert!(s.sent > 750, "{} frames", s.sent);
        }
        // The screen goes still: the cameras get its part, and give it back when it moves.
        sim.streams[0].use_ = 0.0;
        sim.run(10);
        assert!(sim.targets()[1] > shared[1] * 4 / 3, "{:?}, was {shared:?}", sim.targets());
        sim.streams[0].use_ = 1.0;
        sim.run(5);
        assert!(sim.targets()[1] < CAMERA * 2 / 3, "{:?}", sim.targets());
        assert!(sim.streams.iter().all(|s| s.sent > 110), "a stream was starved");
        // One that ends leaves its part to the rest.
        let before = sim.targets()[1];
        sim.uplink.leave(0);
        assert!(sim.uplink.bitrate(1, CAMERA) > before);
    }

    #[test]
    fn a_little_use_of_the_uplink_doesnt_unsettle_the_others() {
        for (speed, use_) in [(2e6, 0.05), (1.5e6, 0.05), (1.5e6, 0.2), (1.5e6, 0.4), (3e6, 0.2)] {
            let mut sim = Sim::new(speed, 40, &[CAMERA, SCREEN]);
            sim.run(30);
            sim.streams[1].use_ = use_;
            sim.run(120);
            let jumps = sim.rates.windows(2).filter(|r| r[0].abs_diff(r[1]) > r[0] / 3).count();
            assert!(jumps <= 1, "{speed} bps, the screen uses {use_} of its part: {jumps} big jumps");
        }
    }

    #[test]
    fn a_partly_used_part_doesnt_stop_growth() {
        for use_ in [0.0, 0.05, 0.2, 0.4, 0.6, 0.8, 1.0] {
            let mut sim = Sim::new(2e6, 40, &[CAMERA, SCREEN]);
            sim.run(30);
            sim.speed = 50e6;
            sim.streams[1].use_ = use_;
            sim.run(60);
            assert_eq!(sim.targets()[0], CAMERA, "the screen uses {use_} of its part");
            // A small camera beside it.
            let mut sim = Sim::new(1.5e6, 40, &[430_000, SCREEN]);
            sim.run(30);
            sim.speed = 50e6;
            sim.streams[1].use_ = use_;
            sim.run(60);
            assert_eq!(sim.targets()[0], 430_000, "the screen uses {use_} of its part");
        }
    }

    #[test]
    fn an_unsteady_round_trip_isnt_a_queue() {
        for (speed, jitter) in [(8e6, 60), (20e6, 60), (20e6, 100)] {
            let mut sim = Sim::new(speed, 40, &[SCREEN]);
            sim.jitter = Duration::from_millis(jitter);
            sim.run(60);
            let low = sim.rates.iter().filter(|&&r| r < SCREEN * 4 / 5).count();
            assert!(low * 10 < sim.rates.len(), "{speed} bps, {jitter} ms: low for {low} of {}", sim.rates.len());
        }
    }

    #[test]
    fn talking_or_not_makes_no_difference() {
        // Silent on a fast link: a pause still finds out that the queue isn't theirs.
        for jitter in [60, 100] {
            let mut sim = Sim::new(50e6, 40, &[SCREEN]);
            sim.talking = false;
            sim.jitter = Duration::from_millis(jitter);
            sim.run(60);
            let low = sim.rates.iter().filter(|&&r| r < SCREEN * 4 / 5).count();
            assert!(low * 10 < sim.rates.len(), "{jitter} ms: low for {low} of {}", sim.rates.len());
        }
        // Speaking up during a pause on a slow one: the first late round trip proves nothing.
        for quiet in (1000..3000).step_by(70) {
            for back in (100..1500).step_by(130) {
                let mut sim = Sim::new(1e6, 40, &[SCREEN]);
                for ms in 0..8000 {
                    sim.talking = !(quiet..quiet + back).contains(&ms);
                    sim.now += Duration::from_millis(1);
                    sim.step();
                }
                let jumped = sim.rates.windows(2).any(|r| r[1] > r[0] / 5 * 6);
                assert!(!jumped, "quiet at {quiet} ms for {back} ms: it jumped back up");
            }
        }
    }

    #[test]
    fn an_unsteady_slow_uplink_doesnt_get_its_old_bitrate_back() {
        // Emptied by the pause, but the round trip settles a little above its best.
        for speed in [6e5, 1e6, 1.5e6] {
            for jitter in [30, 40, 50] {
                for steady in [0, 3] {
                    let mut sim = Sim::new(speed, 40, &[SCREEN]);
                    sim.run(steady);
                    sim.jitter = Duration::from_millis(jitter);
                    sim.run(40);
                    let jumped = sim.rates.windows(2).any(|r| r[1] > r[0] / 5 * 6);
                    assert!(!jumped, "{speed} bps, {jitter} ms of jitter after {steady} s: it jumped back up");
                }
            }
        }
    }

    #[test]
    fn a_frame_sent_during_a_pause_starts_the_wait_again() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        let mut uplink = Uplink::new(start);
        uplink.join();
        assert!(uplink.ready(0, ms(40), None, start));
        uplink.budget = Some(1e6);
        uplink.queue = Some(Queue { last: ms(100), longest: ms(100), windows: PATIENCE, budget: None });
        uplink.pause = Some(None);
        // The line looks empty while a frame that was let through before is still being encoded.
        for i in 0..6 {
            assert!(!uplink.ready(0, ms(140 + i % 2), None, start + ms(i * 10)));
        }
        uplink.sent(0, 5000, start + ms(60));
        assert!(!uplink.ready(0, ms(140), None, start + ms(600)));
        uplink.done(5000, start + ms(700));
        assert!(!uplink.ready(0, ms(141), None, start + ms(701)), "it had only just emptied");
        assert_eq!(uplink.budget, Some(1e6));
    }

    #[test]
    fn a_stall_isnt_a_slow_uplink() {
        for ms in [200, 500, 700, 1000] {
            let mut sim = Sim::new(50e6, 40, &[SCREEN]);
            sim.stalls = Some((Duration::from_millis(5300), Duration::from_millis(ms)));
            sim.run(60);
            assert_eq!(sim.rates.iter().min(), Some(&SCREEN), "stalls of {ms} ms");
        }
    }

    #[test]
    fn a_stream_nobody_watches_doesnt_hold_on_to_its_part() {
        // It sends its first frame, and then nothing until someone comes.
        let mut sim = Sim::new(1.5e6, 40, &[CAMERA, SCREEN]);
        while sim.streams[1].sent == 0 {
            sim.now += Duration::from_millis(1);
            sim.step();
        }
        sim.streams[1].use_ = 0.0;
        sim.run(20);
        let alone = sim.targets()[0];
        assert!(alone > 1_000_000, "the camera got {alone}");
        // Someone comes: it starts at its part, and the two fit the uplink.
        sim.streams[1].use_ = 1.0;
        sim.run(1);
        assert!(sim.streams[1].target < 1_500_000, "started at {}", sim.streams[1].target);
        sim.run(10);
        sim.run(20);
        assert!(sim.targets().iter().sum::<u32>() < 1_800_000, "{:?}", sim.targets());
        assert!(sim.wait_ms(50) <= 40, "voice waited {} ms", sim.wait_ms(50));
        assert!(sim.streams.iter().all(|s| s.sent > 400), "a stream was starved");
    }

    #[test]
    fn an_idle_uplink_proves_nothing() {
        let mut sim = Sim::new(2e6, 40, &[SCREEN]);
        sim.run(30);
        let budget = sim.uplink.budget.expect("a slow uplink has a budget");
        // Small changes, far below the budget, however long they go on.
        sim.streams[0].use_ = 0.05;
        sim.run(120);
        assert_eq!(sim.uplink.budget, Some(budget));
        // Nor does nothing at all.
        sim.streams[0].use_ = 0.0;
        sim.run(60);
        sim.streams[0].use_ = 1.0;
        sim.run(1);
        assert!(sim.rates[0] <= 2_000_000, "woke up at {}", sim.rates[0]);
    }

    #[test]
    fn more_room_is_used_again() {
        let mut sim = Sim::new(1.5e6, 40, &[SCREEN]);
        sim.run(60);
        assert!(sim.targets()[0] < 1_900_000);
        sim.speed = 50e6;
        sim.run(60);
        assert_eq!(sim.targets()[0], SCREEN);
        // Gradually: no step up is bigger than one growth.
        assert!(sim.rates.windows(2).all(|r| f64::from(r[1]) < f64::from(r[0]) * 1.04), "it jumped");
    }

    #[test]
    fn a_longer_round_trip_that_isnt_ours_is_accepted() {
        // The route changed, or something else fills the line.
        for ms in [40, 100, 200] {
            for wanted in [&[SCREEN][..], &[SCREEN, CAMERA, CAMERA]] {
                let mut sim = Sim::new(30e6, 30, wanted);
                sim.run(5);
                sim.elsewhere = Duration::from_millis(ms);
                sim.run(10);
                sim.run(20);
                assert_eq!(sim.targets(), wanted, "{ms} ms longer");
                assert!(sim.streams.iter().all(|s| s.sent >= 600), "{ms} ms longer: frames were held back");
            }
        }
    }

    #[test]
    fn a_pause_nothing_was_measured_in_proves_nothing() {
        for speed in [6e5, 1e6, 2e6] {
            let mut sim = Sim::new(speed, 40, &[SCREEN]);
            (sim.talking, sim.measures) = (false, false);
            sim.run(10);
            assert!(sim.rates.windows(2).all(|r| r[1] < r[0] / 5 * 6), "{speed} bps: it jumped back up");
        }
    }

    #[test]
    fn a_stream_keeps_a_useful_minimum() {
        let mut sim = Sim::new(3e5, 40, &[SCREEN, CAMERA]);
        sim.run(30);
        assert_eq!(sim.targets(), [SCREEN / 6, CAMERA / 6]);
        assert!(sim.streams.iter().all(|s| s.sent > 0));
        for speed in [3e5, 5e5, 8e5] {
            let mut sim = Sim::new(speed, 40, &[SCREEN]);
            sim.run(15);
            sim.run(60);
            let highest = sim.rates.iter().max().copied();
            assert!(highest < Some(SCREEN / 3), "{speed} bps: went up to {highest:?}");
        }
        // Nor is their own queue ever taken for someone else's.
        for (speed, rtt) in [(3e5, 150), (6e5, 10), (6e5, 40), (1e6, 10)] {
            let mut sim = Sim::new(speed, rtt, &[SCREEN, CAMERA, CAMERA, CAMERA, CAMERA]);
            sim.jitter = Duration::from_millis(15);
            sim.run(20);
            sim.run(100);
            assert_eq!(sim.targets()[0], SCREEN / 6, "{speed} bps, {rtt} ms");
            // One frame of each on its way is the least there can be: over a second of the slowest.
            assert!(sim.wait_ms(95) < 2500, "{speed} bps, {rtt} ms: voice waited {} ms", sim.wait_ms(95));
        }
        assert_eq!((floor(430_000), floor(100_000)), (150_000, 100_000), "and never more than it wants");
    }
}
