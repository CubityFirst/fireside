//! This client's ends of the [`bulk`] streams.
//!
//! A stream that breaks is left at that, at either end: the control stream says when the session is
//! over, and may still have something to say.

use anyhow::Context;
use fireside_proto::bulk::{self, Path};
use fireside_proto::{ClientMsg, FrameError, ServerMsg};
use tokio::sync::mpsc;

/// Sends what goes on the bulk stream, opened for the first of it, until the senders are gone.
pub(super) async fn send(conn: quinn::Connection, mut uploads: mpsc::UnboundedReceiver<ClientMsg>) {
    let sent = async {
        let Some(mut msg) = uploads.recv().await else { return Ok(()) };
        let (data, reports) = conn.open_bi().await?;
        data.set_priority(bulk::PRIORITY)?;
        let path = || {
            let path = conn.stats().path;
            Path { rtt: path.rtt, cwnd: path.cwnd }
        };
        let mut stream = bulk::Sender::start(data, reports, path).await?;
        loop {
            stream.send(&msg).await?;
            match uploads.recv().await {
                Some(next) => msg = next,
                None => return anyhow::Ok(()),
            }
        }
    };
    if let Err(e) = sent.await {
        tracing::debug!("sending on the bulk stream: {e:#}");
    }
}

/// Hands each message on the server's bulk stream to `deliver`.
pub(super) async fn receive(conn: quinn::Connection, deliver: impl Fn(ServerMsg)) {
    let received = async {
        let mut stream = loop {
            let (reports, data) = conn.accept_bi().await?;
            if let Some(stream) = bulk::Receiver::accept(data, reports).await? {
                break stream;
            }
        };
        loop {
            match stream.next().await {
                Ok(msg) => deliver(msg),
                Err(FrameError::Unknown(why)) => tracing::debug!("skipped an unknown message: {why}"),
                Err(FrameError::Closed) => return anyhow::Ok(()),
                Err(e) => return Err(e).context("reading"),
            }
        }
    };
    if let Err(e) = received.await {
        tracing::debug!("the server's bulk stream: {e:#}");
    }
}
