//! Asking again soon after the network drops out.
//!
//! QUIC waits twice as long before each retransmission. After ten seconds without a network the next
//! one is up to ten seconds away, and until then neither end notices that the network is back: what
//! was said meanwhile, and any voice behind a full congestion window, waits for it.
//!
//! So while something this end sent has no answer, [`watch`] sends a tiny datagram every
//! [`PATIENCE`]. The first to get through is acknowledged, and QUIC then sends everything lost again
//! at once.
//!
//! It takes both ends. The first nudge through also acknowledges what arrived just before the outage,
//! and the end that hears it takes the outage for the round trip: QUIC's own next try there is then
//! further away than ever. One that nudges as well doesn't depend on that. So nobody nudges an app or a
//! server from before this, or a browser, and nothing changes for them.
//!
//! Nothing is sent while the connection works, or when all it did was acknowledge the other end's
//! packets, so two quiet ends don't keep each other awake.

use std::time::Duration;

use bytes::Bytes;

use crate::congestion::Shared;

/// How long to go without an answer, unless three round trips are longer. QUIC has tried a few times
/// itself by then.
pub(crate) const PATIENCE: Duration = Duration::from_secs(1);
/// When to look again if nothing says that a packet has left: moving to another network replaces what
/// would have. As often as the keep-alive.
const LOOK: Duration = Duration::from_secs(10);

/// Without an answer for this long there's nothing to wait for: both ends give a connection up after half of
/// that. So it isn't kept busy for one that's heard from and never answers.
const GIVE_UP: Duration = Duration::from_secs(60);

/// Frames sent so far that the other end has to acknowledge.
fn asked(conn: &quinn::Connection) -> u64 {
    let f = conn.stats().frame_tx;
    let frames = [
        f.crypto,
        f.data_blocked,
        f.datagram,
        f.handshake_done.into(),
        f.max_data,
        f.max_stream_data,
        f.max_streams_bidi,
        f.max_streams_uni,
        f.new_connection_id,
        f.new_token,
        f.path_challenge,
        f.ping,
        f.reset_stream,
        f.retire_connection_id,
        f.stream_data_blocked,
        f.streams_blocked_bidi,
        f.streams_blocked_uni,
        f.stop_sending,
        f.stream,
    ];
    frames.iter().sum()
}

/// Too short to be voice.
const NUDGE: Bytes = Bytes::from_static(&[0]);

/// Runs for as long as the connection does.
pub(crate) async fn watch(conn: quinn::Connection) {
    tokio::select! {
        _ = conn.closed() => {}
        () = nudging(&conn) => {}
    }
}

async fn nudging(conn: &quinn::Connection) {
    // The clock quinn's congestion controllers are told the time by.
    let clock = || tokio::time::Instant::now().into_std();
    // Read before the count, so that what isn't in the count yet was sent after it.
    let mut since = clock();
    let mut before = asked(conn);
    loop {
        // Everything has been answered: wait until something is sent.
        match Shared::of(conn) {
            Some(shared) => drop(tokio::time::timeout(LOOK, shared.left.notified()).await),
            None => return,
        }
        let (at, now) = (clock(), asked(conn));
        if now == before {
            since = at;
            continue;
        }
        before = now;
        let (mut waiting, mut fine) = (true, at);
        loop {
            tokio::time::sleep(PATIENCE.max(conn.rtt() * 3)).await;
            let (at, now) = (clock(), asked(conn));
            let more = now != before;
            before = now;
            // Only an answer to something recent will do, not the other end's nudges, or it would stop
            // when just this direction is down.
            let answered = Shared::answered(conn).is_some_and(|sent| sent >= since);
            since = at;
            waiting = !answered && (waiting || more);
            if !waiting {
                fine = at;
                if !more {
                    break;
                }
            } else if at - fine < GIVE_UP {
                if let Some(shared) = Shared::of(conn) {
                    shared.let_one_pass();
                }
                let _ = conn.send_datagram(NUDGE);
            }
        }
    }
}
