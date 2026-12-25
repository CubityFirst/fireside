//! A session's outbound queue: what the server has to tell one client, waiting for its writer.
//!
//! Sending never waits, so a broadcast isn't held up by one slow client. The queue is bounded
//! instead: a session with more than [`MAX_QUEUED_BYTES`] waiting isn't reading, and is cut off,
//! as the IRC gateway cuts off a client past its SendQ. Without the bound anyone signed in could
//! ask for history or images in a loop, never read the answers, and have the server hold them
//! all.
//!
//! Pictures and pieces of files for a client that gets everything on one stream have a place of
//! their own beside the queue, for one at a time. It goes when nothing else is waiting, so chat
//! passes all but the one being written.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use fireside_proto::{ServerMsg, frame_len};
use tokio::sync::{Notify, mpsc};

/// Most that may wait in one session's queue, counted as [`cost`]. Bytes rather than messages:
/// one history page or image is half a megabyte, a typing notice a few dozen bytes. A client
/// that's reading stays far below it: its own requests wait at [`BEHIND_BYTES`], and the rest
/// is broadcasts, which are small.
pub const MAX_QUEUED_BYTES: usize = 8 * 1024 * 1024;

/// With more than this waiting, a session hasn't read the answers it already asked for. See
/// [`Sender::caught_up`].
pub const BEHIND_BYTES: usize = 1024 * 1024;

/// What a message counts for while it waits: its size on the wire, which is close to what it
/// holds in memory, plus the slot it takes in the queue, so small messages aren't free.
fn cost(msg: &ServerMsg) -> usize {
    frame_len(msg) + size_of::<ServerMsg>()
}

/// The message wasn't queued: the session is gone, or was cut off for not reading.
#[derive(Debug, PartialEq, Eq)]
pub struct Refused;

struct Shared {
    /// The cost of everything waiting.
    queued: AtomicUsize,
    /// Set for good by the message that didn't fit.
    overflowed: AtomicBool,
    /// Woken when the queue overflows, drains from above [`BEHIND_BYTES`], or loses its receiver.
    changed: Notify,
}

/// The sending half: one per session, cloned to whoever has something to tell it.
#[derive(Clone)]
pub struct Sender {
    tx: mpsc::UnboundedSender<(ServerMsg, usize)>,
    aside: mpsc::Sender<Box<ServerMsg>>,
    shared: Arc<Shared>,
}

/// The receiving half, for the session's writer.
pub struct Receiver {
    rx: mpsc::UnboundedReceiver<(ServerMsg, usize)>,
    aside: mpsc::Receiver<Box<ServerMsg>>,
    shared: Arc<Shared>,
}

pub fn channel() -> (Sender, Receiver) {
    let (tx, rx) = mpsc::unbounded_channel();
    let (aside, from_aside) = mpsc::channel(1);
    let shared =
        Arc::new(Shared { queued: AtomicUsize::new(0), overflowed: AtomicBool::new(false), changed: Notify::new() });
    (Sender { tx, aside, shared: shared.clone() }, Receiver { rx, aside: from_aside, shared })
}

impl Sender {
    /// Queues `msg` without waiting. If it would take the queue past [`MAX_QUEUED_BYTES`] it's
    /// dropped and the queue takes nothing more: whoever serves the session sees
    /// [`Sender::overflowed`] and disconnects it.
    pub fn send(&self, msg: ServerMsg) -> Result<(), Refused> {
        let shared = &self.shared;
        if shared.overflowed.load(Ordering::SeqCst) {
            return Err(Refused);
        }
        let cost = cost(&msg);
        if shared.queued.fetch_add(cost, Ordering::SeqCst) + cost > MAX_QUEUED_BYTES {
            shared.queued.fetch_sub(cost, Ordering::SeqCst);
            shared.overflowed.store(true, Ordering::SeqCst);
            shared.changed.notify_waiters();
            return Err(Refused);
        }
        self.tx.send((msg, cost)).map_err(|_| {
            shared.queued.fetch_sub(cost, Ordering::SeqCst);
            Refused
        })
    }

    /// Queues what the server owes this session however much is waiting already: the direct
    /// messages kept for it, handed over at connect. How many there can be is the server's
    /// setting, not something the client does, so they don't count towards
    /// [`MAX_QUEUED_BYTES`] (a full inbox must never be what keeps its owner out).
    pub fn send_owed(&self, msg: ServerMsg) -> Result<(), Refused> {
        if self.has_overflowed() {
            return Err(Refused);
        }
        self.tx.send((msg, 0)).map_err(|_| Refused)
    }

    /// Waits for the place beside the queue, for an answer that everything in the queue goes ahead
    /// of. `None` once the receiver is gone.
    pub async fn place_aside(&self) -> Option<mpsc::Permit<'_, Box<ServerMsg>>> {
        self.aside.reserve().await.ok()
    }

    /// True once a message didn't fit.
    pub fn has_overflowed(&self) -> bool {
        self.shared.overflowed.load(Ordering::SeqCst)
    }

    /// Resolves once a message didn't fit, however long that takes.
    pub async fn overflowed(&self) {
        loop {
            // Made before the check: it hears every wake-up from here on, polled or not.
            let changed = self.shared.changed.notified();
            if self.has_overflowed() {
                return;
            }
            changed.await;
        }
    }

    /// Waits while more than [`BEHIND_BYTES`] is queued, for holding back a request whose answer
    /// is big: a client that isn't reading gets no more of them, and one on a slow link gets
    /// them as fast as it can take them. Also returns once nothing will drain the queue again.
    pub async fn caught_up(&self) {
        loop {
            let changed = self.shared.changed.notified();
            if self.queued_bytes() <= BEHIND_BYTES || self.has_overflowed() || self.tx.is_closed() {
                return;
            }
            changed.await;
        }
    }

    /// Resolves once the receiver is gone: the connection has ended, and nothing queued from
    /// here on reaches the client.
    pub async fn closed(&self) {
        self.tx.closed().await;
    }

    /// The cost of everything waiting.
    pub fn queued_bytes(&self) -> usize {
        self.shared.queued.load(Ordering::SeqCst)
    }
}

impl Receiver {
    /// The next message, or `None` once every sender is gone. Safe to drop midway.
    pub async fn recv(&mut self) -> Option<ServerMsg> {
        tokio::select! {
            biased;
            next = self.rx.recv() => {
                let (msg, cost) = next?;
                self.took(cost);
                Some(msg)
            }
            Some(answer) = self.aside.recv() => Some(*answer),
        }
    }

    #[cfg(test)]
    pub fn try_recv(&mut self) -> Result<ServerMsg, mpsc::error::TryRecvError> {
        let (msg, cost) = self.rx.try_recv()?;
        self.took(cost);
        Ok(msg)
    }

    fn took(&self, cost: usize) {
        // Only someone in `caught_up` is waiting on this, and only from above the mark.
        if self.shared.queued.fetch_sub(cost, Ordering::SeqCst) > BEHIND_BYTES {
            self.shared.changed.notify_waiters();
        }
    }

    /// How many messages are waiting.
    pub fn len(&self) -> usize {
        self.rx.len() + self.aside.len()
    }

    /// True once a message didn't fit: the session is to be disconnected.
    pub fn has_overflowed(&self) -> bool {
        self.shared.overflowed.load(Ordering::SeqCst)
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        // Nothing will drain the queue now: let go of whoever is waiting for that.
        self.rx.close();
        self.aside.close();
        self.shared.changed.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use fireside_proto::MAX_IMAGE_BYTES;

    use super::*;

    fn image() -> ServerMsg {
        ServerMsg::Image { hash: [7; 32], bytes: vec![0; MAX_IMAGE_BYTES] }
    }

    fn note() -> ServerMsg {
        ServerMsg::UserLeft { session: 1 }
    }

    /// Fills the queue with images until one is refused. Returns how many went in.
    fn fill(tx: &Sender) -> usize {
        let mut sent = 0;
        while tx.send(image()).is_ok() {
            sent += 1;
            assert!(sent <= MAX_QUEUED_BYTES / MAX_IMAGE_BYTES, "the queue never filled up");
        }
        sent
    }

    #[test]
    fn what_waits_is_counted_until_its_taken() {
        let (tx, mut rx) = channel();
        tx.send(image()).unwrap();
        // A big message counts for its bytes, a small one for at least its place in the queue.
        let one = tx.queued_bytes();
        assert!((MAX_IMAGE_BYTES..MAX_IMAGE_BYTES + 1024).contains(&one), "{one}");
        tx.send(note()).unwrap();
        assert!(tx.queued_bytes() - one >= size_of::<ServerMsg>());
        assert_eq!(rx.len(), 2);

        assert_eq!(rx.try_recv(), Ok(image()));
        assert_eq!(rx.try_recv(), Ok(note()));
        assert_eq!(tx.queued_bytes(), 0);
        assert!(!tx.has_overflowed());
    }

    #[test]
    fn a_queue_nobody_reads_overflows_at_the_bound_and_stays_shut() {
        let (tx, mut rx) = channel();
        // A few big messages are enough: it's bytes that are bounded, not how many.
        let sent = fill(&tx);
        assert_eq!(sent, rx.len());
        assert!(sent >= MAX_QUEUED_BYTES / MAX_IMAGE_BYTES - 1, "{sent}");
        assert!(tx.queued_bytes() <= MAX_QUEUED_BYTES);
        assert!(tx.has_overflowed() && rx.has_overflowed());

        // Nothing more goes in, however small, even once there's room again.
        assert_eq!(tx.send(note()), Err(Refused));
        assert_eq!(tx.send_owed(note()), Err(Refused));
        while rx.try_recv().is_ok() {}
        assert_eq!(tx.clone().send(note()), Err(Refused));
        assert_eq!(rx.len(), 0);
    }

    #[test]
    fn small_messages_overflow_it_too() {
        let (tx, rx) = channel();
        let mut sent = 0;
        while tx.send(note()).is_ok() {
            sent += 1;
        }
        assert!(tx.has_overflowed());
        assert_eq!(rx.len(), sent);
        // Each one's slot is counted, so what's held is within the bound, not a multiple of it.
        assert!(sent * size_of::<ServerMsg>() <= MAX_QUEUED_BYTES, "{sent}");
    }

    #[test]
    fn a_reader_that_keeps_up_never_overflows() {
        let (tx, mut rx) = channel();
        for _ in 0..4 * MAX_QUEUED_BYTES / MAX_IMAGE_BYTES {
            tx.send(image()).unwrap();
            rx.try_recv().unwrap();
        }
        assert!(!tx.has_overflowed());
    }

    #[test]
    fn owed_messages_dont_count() {
        let (tx, rx) = channel();
        for _ in 0..2 * MAX_QUEUED_BYTES / MAX_IMAGE_BYTES {
            tx.send_owed(image()).unwrap();
        }
        assert_eq!(tx.queued_bytes(), 0);
        assert!(!tx.has_overflowed());
        // What does count still has the whole bound to itself.
        assert!(fill(&tx) >= MAX_QUEUED_BYTES / MAX_IMAGE_BYTES - 1);
        drop(rx);
    }

    #[tokio::test]
    async fn one_answer_waits_beside_the_queue_and_everything_else_passes_it() {
        let (tx, mut rx) = channel();
        tx.place_aside().await.unwrap().send(Box::new(image()));
        // It isn't what a client that doesn't read is cut off for.
        assert_eq!((tx.queued_bytes(), rx.len()), (0, 1));
        // There's no place for a second until it's gone.
        let second = tokio::spawn({
            let tx = tx.clone();
            async move { tx.place_aside().await.map(drop) }
        });
        tokio::task::yield_now().await;
        assert!(!second.is_finished());
        for _ in 0..3 {
            tx.send(note()).unwrap();
        }
        for _ in 0..3 {
            assert_eq!(rx.recv().await, Some(note()));
        }
        assert!(!second.is_finished());
        assert_eq!(rx.recv().await, Some(image()));
        tokio::time::timeout(Duration::from_secs(5), second).await.expect("woken").unwrap().unwrap();
        // Nobody waits for a place that will never be free.
        tx.place_aside().await.unwrap().send(Box::new(image()));
        drop(rx);
        assert!(tx.place_aside().await.is_none());
    }

    #[tokio::test]
    async fn overflowed_resolves_when_a_message_doesnt_fit() {
        let (tx, _rx) = channel();
        let watcher = tokio::spawn({
            let tx = tx.clone();
            async move { tx.overflowed().await }
        });
        tokio::task::yield_now().await;
        assert!(!watcher.is_finished());
        fill(&tx);
        tokio::time::timeout(Duration::from_secs(5), watcher).await.expect("woken").unwrap();
        // Asked afterwards, it answers at once.
        tokio::time::timeout(Duration::from_secs(5), tx.overflowed()).await.expect("at once");
    }

    #[tokio::test]
    async fn caught_up_waits_for_the_queue_to_drain() {
        let (tx, mut rx) = channel();
        // Nothing waiting, or a little: no wait.
        tokio::time::timeout(Duration::from_secs(5), tx.caught_up()).await.expect("at once");
        tx.send(image()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), tx.caught_up()).await.expect("at once");

        // Three images are more than the mark.
        tx.send(image()).unwrap();
        tx.send(image()).unwrap();
        assert!(tx.queued_bytes() > BEHIND_BYTES);
        let waiter = tokio::spawn({
            let tx = tx.clone();
            async move { tx.caught_up().await }
        });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        // Two are still just over it: taking one isn't enough.
        rx.recv().await.unwrap();
        assert!(tx.queued_bytes() > BEHIND_BYTES);
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        rx.recv().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), waiter).await.expect("woken").unwrap();
        assert!(tx.queued_bytes() <= BEHIND_BYTES);
    }

    #[tokio::test]
    async fn caught_up_gives_up_when_nothing_will_drain_the_queue() {
        // The writer is gone.
        let (tx, rx) = channel();
        for _ in 0..3 {
            tx.send(image()).unwrap();
        }
        let waiter = tokio::spawn({
            let tx = tx.clone();
            async move { tx.caught_up().await }
        });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        drop(rx);
        tokio::time::timeout(Duration::from_secs(5), waiter).await.expect("woken").unwrap();
        assert_eq!(tx.send(note()), Err(Refused));

        // Or the queue overflowed, and the session is about to be dropped.
        let (tx, _rx) = channel();
        fill(&tx);
        tokio::time::timeout(Duration::from_secs(5), tx.caught_up()).await.expect("at once");
    }
}
