//! Cubic, with a floor under its window while there's voice to send.
//!
//! The floor is the voice offered over the last round trip (plus [`SLACK`]): what's in flight when
//! every voice packet leaves at once. There is none without voice, so file transfers and video on
//! their own are plain Cubic.
//!
//! A floor that ignored congestion would keep a link overloaded, so two things limit it:
//!
//! - **Loss:** it's never more than [`FAIR_SHARES`] times what TCP would have in flight at the
//!   measured loss rate. That's plenty for a call at a few percent, and next to nothing when most
//!   packets are lost.
//! - **Delay:** the round trip it's sized by is the shortest seen, so a queue building up on the
//!   way doesn't raise it.

use std::any::Any;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use quinn::congestion::{Controller, ControllerFactory, ControllerMetrics, Cubic, CubicConfig};
use tokio::sync::Notify;

/// How much longer than the shortest round trip an acknowledgement may take: it can be held back
/// for 25 ms, and networks jitter.
const SLACK: Duration = Duration::from_millis(50);
/// Loss is averaged over about this many packets.
const LOSS_PACKETS: f64 = 256.0;
/// Bytes taken to have arrived before anything did, so one early loss doesn't look like a lot.
const LOSS_PRIOR: f64 = 32_768.0;
/// How many TCP connections' worth of a lossy link voice may take. Voice can't slow down the way
/// a transfer can, and a call is small. One share is too few for ten people talking at 3% loss;
/// three mostly add loss on links that are too slow anyway.
const FAIR_SHARES: u64 = 2;
/// Header, tag and framing QUIC adds to a voice packet, roughly.
const OVERHEAD: u64 = 40;

/// Bytes over the last little while.
#[derive(Debug, Default, Clone)]
pub(crate) struct Recent {
    events: VecDeque<(Instant, u64)>,
    total: u64,
}

impl Recent {
    pub fn add(&mut self, now: Instant, bytes: u64, horizon: Duration) {
        self.events.push_back((now, bytes));
        self.total += bytes;
        self.expire(now, horizon);
    }

    pub fn total(&self) -> u64 {
        self.total
    }

    fn expire(&mut self, now: Instant, horizon: Duration) {
        while let Some(&(at, bytes)) = self.events.front()
            && now.saturating_duration_since(at) > horizon
        {
            self.events.pop_front();
            self.total -= bytes;
        }
    }
}

/// What a connection's congestion controller and its [`VoiceLink`](crate::VoiceLink) tell each
/// other.
#[derive(Debug, Default)]
pub(crate) struct Shared {
    offered: Mutex<Offered>,
    /// Told whenever a packet leaves, for the [`VoiceLink`](crate::VoiceLink)'s queue.
    pub sent: Notify,
    /// The same, for [`crate::nudge`].
    pub left: Notify,
    /// The next packet may leave however full the window is.
    pass: AtomicBool,
}

#[derive(Debug, Default)]
struct Offered {
    recent: Recent,
    /// How far back counts. Zero until there's been a round trip.
    horizon: Duration,
}

impl Shared {
    /// A connection's, if it uses this module's controller. It changes when the connection moves
    /// to another network, so don't keep it.
    pub fn of(conn: &quinn::Connection) -> Option<Arc<Self>> {
        let controller = conn.congestion_state().into_any().downcast::<VoiceFloor>().ok()?;
        Some(controller.shared)
    }

    /// When the last packet `conn` has had an answer to was sent.
    pub fn answered(conn: &quinn::Connection) -> Option<Instant> {
        conn.congestion_state().into_any().downcast::<VoiceFloor>().ok()?.answered
    }

    /// Lets one packet leave although the window is full of packets nobody has answered, as QUIC does
    /// with its own probes.
    pub fn let_one_pass(&self) {
        self.pass.store(true, Ordering::Relaxed);
    }

    /// There's a voice packet to send.
    pub fn offer(&self, now: Instant, len: usize) {
        let mut offered = self.offered.lock().unwrap();
        let horizon = offered.horizon;
        offered.recent.add(now, len as u64 + OVERHEAD, horizon);
    }
}

/// Builds the controller for each of a connection's paths.
#[derive(Debug, Default)]
pub struct VoiceFloorConfig;

impl ControllerFactory for VoiceFloorConfig {
    fn build(self: Arc<Self>, now: Instant, current_mtu: u16) -> Box<dyn Controller> {
        Box::new(VoiceFloor {
            cubic: Cubic::new(Arc::new(CubicConfig::default()), now, current_mtu),
            shared: Arc::default(),
            mtu: current_mtu.into(),
            acked: LOSS_PRIOR,
            lost: 0.0,
            in_flight: 0,
            answered: None,
        })
    }
}

#[derive(Debug, Clone)]
struct VoiceFloor {
    cubic: Cubic,
    shared: Arc<Shared>,
    mtu: u64,
    /// Bytes acknowledged and lost, older ones counting less and less.
    acked: f64,
    lost: f64,
    /// Bytes nobody has acknowledged, give or take a few packets: quinn doesn't mention its MTU probes.
    in_flight: u64,
    /// When the last packet that has been acknowledged was sent.
    answered: Option<Instant>,
}

impl VoiceFloor {
    fn floor(&self) -> u64 {
        let offered = self.shared.offered.lock().unwrap().recent.total;
        if offered == 0 {
            return 0;
        }
        let fair = tcp_window(self.lost / (self.acked + self.lost), self.mtu);
        // quinn sends only while a full packet more would fit.
        offered.min(fair.saturating_mul(FAIR_SHARES)) + self.mtu
    }
}

/// What a TCP connection has in flight at this loss rate (RFC 5348 section 3.1, times the round
/// trip). Voice packets are small, but as in RFC 4828 they get what full-size ones would.
fn tcp_window(loss: f64, mtu: u64) -> u64 {
    if loss <= 0.0 {
        return u64::MAX / 2;
    }
    let timeouts = 12.0 * (3.0 * loss / 8.0).sqrt() * loss * (1.0 + 32.0 * loss * loss);
    (mtu as f64 / ((2.0 * loss / 3.0).sqrt() + timeouts)) as u64
}

impl Controller for VoiceFloor {
    fn on_sent(&mut self, now: Instant, bytes: u64, last_packet_number: u64) {
        self.cubic.on_sent(now, bytes, last_packet_number);
        self.in_flight += bytes;
        self.shared.pass.store(false, Ordering::Relaxed);
        self.shared.sent.notify_one();
        self.shared.left.notify_one();
    }

    fn on_ack(&mut self, now: Instant, sent: Instant, bytes: u64, app_limited: bool, rtt: &quinn_proto::RttEstimator) {
        self.cubic.on_ack(now, sent, bytes, app_limited, rtt);
        self.answered = self.answered.max(Some(sent));
        let keep = 1.0 - 1.0 / LOSS_PACKETS;
        self.acked = self.acked * keep + bytes as f64;
        self.lost *= keep;
        let horizon = rtt.min() + SLACK;
        let mut offered = self.shared.offered.lock().unwrap();
        offered.horizon = horizon;
        offered.recent.expire(now, horizon);
    }

    fn on_end_acks(&mut self, now: Instant, in_flight: u64, app_limited: bool, largest_acked: Option<u64>) {
        self.cubic.on_end_acks(now, in_flight, app_limited, largest_acked);
        self.in_flight = in_flight;
    }

    fn on_congestion_event(&mut self, now: Instant, sent: Instant, persistent: bool, lost_bytes: u64) {
        self.cubic.on_congestion_event(now, sent, persistent, lost_bytes);
        // None were lost when a router marked them instead, which means the same.
        self.lost += if lost_bytes == 0 { self.mtu } else { lost_bytes } as f64;
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.cubic.on_mtu_update(new_mtu);
        self.mtu = new_mtu.into();
    }

    fn window(&self) -> u64 {
        let window = self.cubic.window().max(self.floor());
        // quinn sends only while a full packet more would fit. One more for an MTU probe on its way.
        if self.shared.pass.load(Ordering::Relaxed) { window.max(self.in_flight + self.mtu * 3) } else { window }
    }

    fn metrics(&self) -> ControllerMetrics {
        let mut metrics = self.cubic.metrics();
        metrics.congestion_window = self.window();
        metrics
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }

    fn initial_window(&self) -> u64 {
        self.cubic.initial_window()
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A connection that lost something ten times over, `lost` bytes each time, with `voice`
    /// bytes offered since. Returns its window and what plain Cubic's would be.
    fn after_losses(lost: u64, voice: usize) -> (u64, u64) {
        let mut now = Instant::now();
        let cubic = Cubic::new(Arc::default(), now, 1200);
        let shared = Arc::<Shared>::default();
        shared.offered.lock().unwrap().horizon = Duration::from_millis(150);
        let mut floored = VoiceFloor {
            cubic,
            shared: shared.clone(),
            mtu: 1200,
            acked: LOSS_PRIOR,
            lost: 0.0,
            in_flight: 0,
            answered: None,
        };
        for _ in 0..10 {
            now += Duration::from_millis(100);
            floored.on_congestion_event(now, now, false, lost);
        }
        if voice > 0 {
            shared.offer(now, voice);
        }
        (floored.window(), floored.cubic.window())
    }

    #[test]
    fn without_voice_it_is_plain_cubic() {
        let (window, cubic) = after_losses(1, 0);
        assert_eq!(window, cubic);
    }

    #[test]
    fn a_little_loss_leaves_room_for_the_voice_there_is() {
        let (window, cubic) = after_losses(1, 10_000);
        assert!(cubic < 3_000 && window > 10_000, "{window}, {cubic}");
    }

    #[test]
    fn heavy_loss_takes_the_floor_away() {
        let (window, cubic) = after_losses(5_000, 10_000);
        assert_eq!(window, cubic);
    }

    #[test]
    fn voice_stops_counting_once_it_is_old() {
        let mut recent = Recent::default();
        let start = Instant::now();
        let horizon = Duration::from_millis(100);
        recent.add(start, 500, horizon);
        recent.add(start + horizon, 300, horizon);
        assert_eq!(recent.total, 800);
        recent.expire(start + horizon * 2, horizon);
        assert_eq!(recent.total, 300);
    }
}
