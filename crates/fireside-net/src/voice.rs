//! Voice packets on their way into a QUIC connection.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::congestion::{Recent, Shared};

/// QUIC gets at most as much voice as there was in this long. It sends voice ahead of files and video,
/// but only voice it has: with less than this, they take the room when the congestion window opens.
const HANDED_OVER: Duration = Duration::from_millis(60);
/// How long a voice packet may wait on top of that. Receivers hold back 40 to 100 ms of audio, so after
/// both, with the network still ahead of it, it has missed its turn.
const MAX_WAIT: Duration = Duration::from_millis(40);

/// A connection's voice. QUIC's own datagram buffer can't drop packets by age, so it only gets
/// the last little while's worth ([`HANDED_OVER`]), and the rest waits here. Send all the
/// connection's datagrams through one of these and its clones.
#[derive(Clone, Debug)]
pub struct VoiceLink {
    conn: quinn::Connection,
    waiting: Arc<Waiting>,
    /// These end with the last clone, so they don't keep the connection open.
    _pump: Arc<AbortOnDrop>,
    nudging_task: Option<Arc<AbortOnDrop>>,
}

#[derive(Debug)]
struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Debug)]
struct Waiting {
    queue: Mutex<Queue>,
    /// Told when the queue stops being empty.
    filled: Notify,
    /// [`quinn::Connection::datagram_send_buffer_space`] with nothing in it.
    empty_space: usize,
}

#[derive(Debug, Default)]
struct Queue {
    packets: VecDeque<(Instant, Bytes)>,
    /// All voice of the last [`HANDED_OVER`], sized as in QUIC's buffer.
    recent: Recent,
}

impl VoiceLink {
    /// Needs a tokio runtime.
    pub fn new(conn: quinn::Connection) -> Self {
        let waiting = Arc::new(Waiting {
            queue: Mutex::default(),
            filled: Notify::new(),
            empty_space: conn.datagram_send_buffer_space(),
        });
        let pump = tokio::spawn(pump(conn.clone(), waiting.clone()));
        Self { conn, waiting, _pump: Arc::new(AbortOnDrop(pump)), nudging_task: None }
    }

    /// Also has the connection notice sooner that the network is back after dropping out, by sending a
    /// datagram too short to be voice (see `nudge.rs`). Only for when the other end does this too: one
    /// that doesn't comes back later than without it, or not at all.
    pub fn nudging(mut self) -> Self {
        self.nudging_task = Some(Arc::new(AbortOnDrop(tokio::spawn(crate::nudge::watch(self.conn.clone())))));
        self
    }

    /// Whether it's [`VoiceLink::nudging`].
    pub fn nudges(&self) -> bool {
        self.nudging_task.is_some()
    }

    pub fn conn(&self) -> &quinn::Connection {
        &self.conn
    }

    /// Fire and forget, from any thread. False if the packet can't be sent at all: the connection
    /// is gone, or it's too big.
    pub fn send(&self, packet: Bytes) -> bool {
        let now = Instant::now();
        if let Some(shared) = Shared::of(&self.conn) {
            shared.offer(now.into_std(), packet.len());
        }
        let mut queue = self.waiting.queue.lock().unwrap();
        queue.recent.add(now.into_std(), (packet.len() + size_of::<Bytes>()) as u64, HANDED_OVER);
        if queue.packets.is_empty() {
            if self.waiting.fits(&self.conn, &queue.recent, &packet) {
                return self.conn.send_datagram(packet).is_ok();
            }
            self.waiting.filled.notify_one();
        }
        queue.packets.push_back((now, packet));
        self.conn.close_reason().is_none()
    }
}

impl Waiting {
    /// Whether QUIC may have `packet` too: enough to fill the next packet it sends, or `recent`.
    fn fits(&self, conn: &quinn::Connection, recent: &Recent, packet: &Bytes) -> bool {
        let buffered = self.empty_space.saturating_sub(conn.datagram_send_buffer_space());
        let most = |room: usize| room.max(recent.total() as usize);
        buffered == 0 || conn.max_datagram_size().is_some_and(|room| buffered + packet.len() <= most(room))
    }

    /// Drops what has waited too long and hands over what fits. Returns when the oldest packet
    /// still waiting expires.
    fn advance(&self, conn: &quinn::Connection) -> Option<Instant> {
        let now = Instant::now();
        let mut queue = self.queue.lock().unwrap();
        while let Some((since, packet)) = queue.packets.front() {
            if now - *since <= MAX_WAIT {
                if !self.fits(conn, &queue.recent, packet) {
                    return Some(*since + MAX_WAIT);
                }
                let _ = conn.send_datagram(packet.clone());
            }
            queue.packets.pop_front();
        }
        None
    }
}

async fn pump(conn: quinn::Connection, waiting: Arc<Waiting>) {
    loop {
        waiting.filled.notified().await;
        while let Some(expires) = waiting.advance(&conn) {
            // A millisecond past it, so it's gone when this wakes up.
            let expired = tokio::time::sleep_until(expires + Duration::from_millis(1));
            match Shared::of(&conn) {
                Some(shared) => tokio::select! {
                    biased;
                    () = shared.sent.notified() => {}
                    () = expired => {}
                },
                None => expired.await,
            }
        }
    }
}
