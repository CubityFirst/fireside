//! The bulk streams: files, pictures and sound clips, apart from the control stream so chat
//! doesn't wait behind them.
//!
//! From [`SINCE`], over QUIC only (browsers keep everything on the control stream), each side
//! opens one bidirectional stream the first time it has something big to send:
//!
//! ```text
//! sender -> receiver:  [STREAM_BULK] then frames, as on the control stream
//! receiver -> sender:  [bytes received so far: u64 BE] at least every REPORT_EVERY bytes
//! ```
//!
//! - **Client to server**: [`crate::ClientMsg::StartUpload`], [`crate::ClientMsg::UploadChunk`],
//!   [`crate::ClientMsg::CancelUpload`], [`crate::ClientMsg::UploadImage`] and
//!   [`crate::AdminAction::AddSound`]. Everything about an upload goes this way, so its start,
//!   pieces and cancellation stay in order.
//! - **Server to client**: the answers to [`crate::ClientMsg::FetchAttachment`],
//!   [`crate::ClientMsg::FetchImage`] and [`crate::ClientMsg::FetchSound`], including those that
//!   say there's nothing. Those of one kind are in the order they were asked for, and files
//!   mostly go before pictures, and those before sound clips.
//!
//! All else stays on the control stream, `UploadProgress` too. Nothing orders one stream against
//! the other, so what depends on a file waits for word of it: a message names a file only once
//! the server has confirmed all of it.
//!
//! # Holding back
//!
//! The stream has a lower [`PRIORITY`] than everything else, but that only picks what leaves
//! next. What has left already sits in the queue of the slowest link on the way, and chat and
//! voice wait behind it there. So the sender also limits how much is on its way ([`Pace`]): as
//! much as keeps the link busy, and no more than adds about [`TARGET_DELAY`] to the round trip.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::{Duration, Instant};

use serde::{Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

use crate::{FrameError, MAX_FRAME, encode_frame};

/// First version with bulk streams.
pub const SINCE: u32 = 45;
/// First byte of a bulk stream, so other features can use bidirectional streams later.
pub const STREAM_BULK: u8 = 0x42;
/// QUIC priority of what's sent on it: below video (-1), which is below the control stream (0).
pub const PRIORITY: i32 = -2;
/// The receiver reports at least this often, in bytes. Senders write in pieces of at most this.
pub const REPORT_EVERY: usize = 16 * 1024;
/// Chunks of one file a client may have on their way with a peer that has bulk streams, where
/// [`Pace`] is what holds them back. Enough for 100 Mbit/s at 150 ms.
pub const WINDOW: usize = 32;

/// How much longer than it has to be [`Pace`] lets the round trip get.
pub const TARGET_DELAY: Duration = Duration::from_millis(15);
/// Least and most that may be on its way. The least must be two reports' worth: the receiver
/// can be holding back almost one.
const MIN_IN_FLIGHT: u64 = 2 * REPORT_EVERY as u64;
const MAX_IN_FLIGHT: u64 = 4 << 20;
/// How often the round trip is measured afresh with no queue of ours, so a route that got longer,
/// or a queue someone else keeps full, isn't taken for our own doing for ever.
const MEASURE_EVERY: Duration = Duration::from_secs(10);

/// What the connection knows about the way to the peer.
#[derive(Debug, Clone, Copy)]
pub struct Path {
    pub rtt: Duration,
    /// The congestion window: what the connection would have on its way at most, in bytes.
    pub cwnd: u64,
}

/// Decides how much bulk data may be on its way at once.
///
/// Doubles it each round trip until the round trip starts to grow, which means a queue is
/// building up, then steers for a queue of [`TARGET_DELAY`].
#[derive(Debug)]
pub struct Pace {
    limit: u64,
    sent: u64,
    received: u64,
    /// The round trip with no queue, as far as we know.
    base: Duration,
    /// Still doubling, up to this.
    starting: Option<u64>,
    /// Once it isn't: the limit is looked at again when this much has been received.
    round: u64,
    measure_at: Instant,
    /// Holding back until then, to measure, and the limit before that.
    measuring: Option<(Instant, u64)>,
}

impl Pace {
    pub fn new(now: Instant, path: Path) -> Self {
        Self {
            limit: 2 * MIN_IN_FLIGHT,
            sent: 0,
            received: 0,
            base: path.rtt,
            starting: Some(MAX_IN_FLIGHT),
            round: 0,
            measure_at: now + MEASURE_EVERY,
            measuring: None,
        }
    }

    pub fn in_flight(&self) -> u64 {
        self.sent - self.received
    }

    /// Whether `bytes` more may go now.
    pub fn may_send(&self, bytes: usize) -> bool {
        self.in_flight() + bytes as u64 <= self.limit
    }

    pub fn sent(&mut self, bytes: usize) {
        self.sent += bytes as u64;
    }

    /// The receiver says it has the first `received` bytes. False if that can't be.
    pub fn received(&mut self, received: u64, now: Instant, path: Path) -> bool {
        if received < self.received || received > self.sent {
            return false;
        }
        // With less than that to send, the limit isn't what's holding it back.
        let busy = self.in_flight() >= self.limit / 2;
        let news = received - self.received;
        self.received = received;
        self.base = self.base.min(path.rtt);
        if let Some((until, before)) = self.measuring {
            if now < until {
                return true;
            }
            // Back to where it was, or to finding out if the way there has changed.
            let longer = path.rtt > self.base + TARGET_DELAY;
            self.starting = Some(if longer { MAX_IN_FLIGHT } else { before });
            self.base = path.rtt;
            self.measuring = None;
            self.measure_at = now + MEASURE_EVERY;
        } else if now >= self.measure_at {
            // Somewhat less than the link holds by itself, for long enough for the queue to drain
            // and the smoothed round trip to follow.
            self.measuring = Some((now + (path.rtt * 3).max(Duration::from_millis(100)), self.limit));
            let bare = self.base.as_secs_f64() / (self.base + TARGET_DELAY).as_secs_f64();
            self.limit = ((self.limit as f64 * bare * 0.75) as u64).max(MIN_IN_FLIGHT);
            return true;
        }
        match self.starting {
            Some(most) if path.rtt - self.base < TARGET_DELAY / 2 => {
                if busy {
                    self.limit = (self.limit + news).min(most);
                }
                if self.limit == most {
                    self.settle();
                }
            }
            None if received < self.round => {}
            _ => {
                let factor = (self.base + TARGET_DELAY).as_secs_f64() / path.rtt.as_secs_f64().max(1e-6);
                self.limit = (self.limit as f64 * factor.clamp(0.5, if busy { 1.5 } else { 1.0 })) as u64;
                self.settle();
            }
        }
        // Past what the connection lets out it would only wait here instead, out of our hands
        // when the congestion window opens. Twice that, so the window still sees use and grows.
        self.limit = self.limit.min(2 * path.cwnd).clamp(MIN_IN_FLIGHT, MAX_IN_FLIGHT);
        true
    }

    /// Leaves the limit alone until what's sent under it from now on is back: only that shows what
    /// it does.
    fn settle(&mut self) {
        self.starting = None;
        self.round = self.sent + self.limit;
    }
}

/// The sending end of a bulk stream.
pub struct Sender<W, R, P> {
    data: W,
    reports: R,
    path: P,
    pace: Pace,
    /// The report being read, and how much of it is here.
    report: [u8; 8],
    have: usize,
}

impl<W, R, P> Sender<W, R, P>
where
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
    P: Fn() -> Path,
{
    /// Starts a stream that was just opened. `path` says how the connection is doing.
    pub async fn start(mut data: W, reports: R, path: P) -> io::Result<Self> {
        data.write_all(&[STREAM_BULK]).await?;
        let pace = Pace::new(Instant::now(), path());
        Ok(Self { data, reports, path, pace, report: [0; 8], have: 0 })
    }

    /// Sends one message, as fast as [`Pace`] allows. Fails if the connection is gone or the
    /// receiver doesn't keep to the protocol: the stream is no use after that.
    pub async fn send<T: Serialize>(&mut self, msg: &T) -> Result<(), FrameError> {
        let frame = encode_frame(msg)?;
        for part in frame.chunks(REPORT_EVERY) {
            std::future::poll_fn(|cx| self.poll_room(cx, part.len())).await?;
            self.data.write_all(part).await?;
            self.pace.sent(part.len());
        }
        Ok(())
    }

    /// Takes in the reports that have arrived, then waits for more until `bytes` may go.
    fn poll_room(&mut self, cx: &mut Context<'_>, bytes: usize) -> Poll<io::Result<()>> {
        while let Poll::Ready(report) = self.poll_report(cx) {
            if !self.pace.received(report?, Instant::now(), (self.path)()) {
                return Poll::Ready(Err(io::Error::new(io::ErrorKind::InvalidData, "impossible report")));
            }
        }
        if self.pace.may_send(bytes) { Poll::Ready(Ok(())) } else { Poll::Pending }
    }

    fn poll_report(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        while self.have < self.report.len() {
            let mut buf = ReadBuf::new(&mut self.report[self.have..]);
            ready!(Pin::new(&mut self.reports).poll_read(cx, &mut buf))?;
            let read = buf.filled().len();
            if read == 0 {
                return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
            }
            self.have += read;
        }
        self.have = 0;
        Poll::Ready(Ok(u64::from_be_bytes(self.report)))
    }
}

/// The receiving end of a bulk stream.
pub struct Receiver<R, W> {
    data: R,
    reports: W,
    received: u64,
    reported: u64,
}

impl<R, W> Receiver<R, W>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    /// Takes on a stream the peer opened. `None` if it's for something else.
    pub async fn accept(mut data: R, reports: W) -> io::Result<Option<Self>> {
        let kind = data.read_u8().await?;
        Ok((kind == STREAM_BULK).then_some(Self { data, reports, received: 0, reported: 0 }))
    }

    /// The next message, as [`crate::read_frame`]. Not safe to drop midway.
    pub async fn next<T: DeserializeOwned>(&mut self) -> Result<T, FrameError> {
        let mut len = [0u8; 4];
        match self.fill(&mut len).await {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Err(FrameError::Closed),
            filled => filled?,
        }
        let len = u32::from_be_bytes(len) as usize;
        if len > MAX_FRAME {
            return Err(FrameError::TooLarge(len));
        }
        let mut body = vec![0u8; len];
        self.fill(&mut body).await?;
        ciborium::from_reader(body.as_slice()).map_err(|e| FrameError::Unknown(e.to_string()))
    }

    async fn fill(&mut self, mut buf: &mut [u8]) -> io::Result<()> {
        while !buf.is_empty() {
            let most = buf.len().min(REPORT_EVERY);
            let read = self.data.read(&mut buf[..most]).await?;
            if read == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            buf = &mut buf[read..];
            self.received += read as u64;
            if self.received - self.reported >= REPORT_EVERY as u64 {
                self.reports.write_all(&self.received.to_be_bytes()).await?;
                self.reported = self.received;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use crate::{AttachmentId, ServerMsg, attachment::CHUNK};

    /// Sends without end for `secs` over a link of `mbit` whose empty round trip is `rtt(t)` ms at
    /// second `t`, with an unlimited queue. Returns the delay the queue added and what got
    /// through, in Mbit/s, over the last half.
    fn over(mbit: f64, rtt: impl Fn(f64) -> f64, secs: f64) -> (f64, f64) {
        let start = Instant::now();
        let at = |t: f64| start + Duration::from_secs_f64(t);
        let rate = mbit * 1e6 / 8.0;
        let (mut t, mut free) = (0.0f64, 0.0f64);
        let mut path = Path { rtt: Duration::from_secs_f64(rtt(0.0) / 1e3), cwnd: 64 << 20 };
        let mut pace = Pace::new(start, path);
        let mut on_the_way: VecDeque<(f64, u64, f64)> = VecDeque::new();
        let (mut worst, mut got) = (0.0f64, 0.0);
        while t < secs {
            while pace.may_send(REPORT_EVERY) {
                pace.sent(REPORT_EVERY);
                let queued = (free - t).max(0.0);
                free = free.max(t) + REPORT_EVERY as f64 / rate;
                let trip = rtt(t) / 1e3;
                on_the_way.push_back((free + trip, pace.sent, trip + queued));
                if t > secs / 2.0 {
                    worst = worst.max(queued);
                }
            }
            let (back, total, measured) = on_the_way.pop_front().expect("something is always on its way");
            t = t.max(back);
            path.rtt = Duration::from_secs_f64(measured);
            assert!(pace.received(total, at(t), path));
            if t > secs / 2.0 {
                got += REPORT_EVERY as f64;
            }
        }
        (worst * 1e3, got * 8.0 / 1e6 / (secs / 2.0))
    }

    #[test]
    fn fills_the_link_without_filling_its_queue() {
        for (mbit, rtt) in [(10.0, 40.0), (50.0, 40.0), (50.0, 150.0), (100.0, 5.0), (100.0, 150.0)] {
            let (delay, got) = over(mbit, |_| rtt, 30.0);
            assert!(got > mbit * 0.85, "{mbit} Mbit/s at {rtt} ms: only {got:.1}");
            assert!(delay < 60.0, "{mbit} Mbit/s at {rtt} ms: {delay:.0} ms queued");
        }
    }

    #[test]
    fn a_longer_route_isnt_taken_for_a_queue_for_ever() {
        // Someone else's queue adds 100 ms from the fifth second on.
        let (_, got) = over(50.0, |t| if t < 5.0 { 40.0 } else { 140.0 }, 40.0);
        assert!(got > 40.0, "only {got:.1} of 50 Mbit/s");
    }

    #[test]
    fn never_far_past_the_congestion_window() {
        let now = Instant::now();
        let path = Path { rtt: Duration::from_millis(40), cwnd: 50_000 };
        let mut pace = Pace::new(now, path);
        for _ in 0..200 {
            while pace.may_send(REPORT_EVERY) {
                pace.sent(REPORT_EVERY);
            }
            assert!(pace.in_flight() <= 2 * path.cwnd, "{}", pace.in_flight());
            assert!(pace.received(pace.received + REPORT_EVERY as u64, now, path));
        }
    }

    fn piece(offset: u64) -> ServerMsg {
        ServerMsg::AttachmentChunk { id: AttachmentId([3; 16]), offset, total: 1 << 30, data: vec![7; CHUNK] }
    }

    fn path() -> Path {
        Path { rtt: Duration::from_millis(1), cwnd: 1 << 20 }
    }

    #[tokio::test]
    async fn messages_arrive_whole_and_in_order() {
        let (near, far) = tokio::io::duplex(5000);
        let sent = tokio::spawn(async move {
            let (reports, data) = tokio::io::split(near);
            let mut tx = Sender::start(data, reports, path).await.unwrap();
            for n in 0..100 {
                tx.send(&piece(n)).await.unwrap();
            }
        });
        let (data, reports) = tokio::io::split(far);
        let mut rx = Receiver::accept(data, reports).await.unwrap().expect("a bulk stream");
        for n in 0..100 {
            assert_eq!(rx.next::<ServerMsg>().await.unwrap(), piece(n));
        }
        sent.await.unwrap();
        assert!(matches!(rx.next::<ServerMsg>().await, Err(FrameError::Closed)));
    }

    #[tokio::test]
    async fn a_receiver_that_doesnt_read_is_sent_no_more() {
        // Room for far more than may be on its way.
        let (near, far) = tokio::io::duplex(64 << 20);
        let (reports, data) = tokio::io::split(near);
        let mut tx = Sender::start(data, reports, path).await.unwrap();
        let mut whole = 0;
        while tokio::time::timeout(Duration::from_millis(100), tx.send(&piece(whole))).await.is_ok() {
            whole += 1;
        }
        assert!(tx.pace.in_flight() <= 2 * MIN_IN_FLIGHT);
        drop(far);
    }

    #[tokio::test]
    async fn impossible_reports_end_it() {
        let (near, mut far) = tokio::io::duplex(1 << 20);
        let (reports, data) = tokio::io::split(near);
        let mut tx = Sender::start(data, reports, path).await.unwrap();
        far.write_all(&u64::MAX.to_be_bytes()).await.unwrap();
        assert!(matches!(tx.send(&piece(0)).await, Err(FrameError::Io(_))));
    }

    #[tokio::test]
    async fn other_kinds_of_stream_arent_taken_for_one() {
        assert!(Receiver::accept(&[0u8][..], Vec::new()).await.unwrap().is_none());
    }
}
