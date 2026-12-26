//! The connection under a session: a native QUIC connection, or a browser's WebTransport
//! session riding on one.

use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::{BufMut, Bytes, BytesMut};
use fireside_net::VoiceLink;
use fireside_proto::bulk::TARGET_DELAY;
use fireside_proto::voice::NUDGES_SINCE;
use tokio::io::AsyncWrite;

#[derive(Clone)]
pub struct Link {
    conn: quinn::Connection,
    voice: VoiceLink,
    /// WebTransport datagrams start with the session's quarter stream ID (a QUIC varint). Native
    /// connections send voice packets bare.
    datagram_prefix: Option<Bytes>,
    /// The stream that carried a WebTransport session's CONNECT request.
    session_stream: Option<u64>,
}

impl Link {
    pub fn quic(conn: quinn::Connection) -> Self {
        Self { voice: VoiceLink::new(conn.clone()), conn, datagram_prefix: None, session_stream: None }
    }

    pub fn webtransport(conn: quinn::Connection, session_stream: u64) -> Self {
        Self {
            voice: VoiceLink::new(conn.clone()),
            conn,
            datagram_prefix: Some(varint(session_stream / 4)),
            session_stream: Some(session_stream),
        }
    }

    /// Notices sooner that the network is back, if this is an app of a `version` that does so as well.
    /// Browsers can't.
    pub fn nudging_with(mut self, version: u32) -> Self {
        if !self.is_web() && version >= NUDGES_SINCE {
            self.voice = self.voice.nudging();
        }
        self
    }

    pub fn is_web(&self) -> bool {
        self.datagram_prefix.is_some()
    }

    /// The bare QUIC connection, for native clients only: browsers don't send video.
    pub fn native(&self) -> Option<&quinn::Connection> {
        (!self.is_web()).then_some(&self.conn)
    }

    /// A new stream to the client, for a video frame. A WebTransport one starts by naming its
    /// session, which the browser takes off again.
    pub async fn open_uni(&self) -> anyhow::Result<quinn::SendStream> {
        let mut send = self.conn.open_uni().await?;
        if let Some(session) = self.session_stream {
            send.write_all(&uni_header(session)).await?;
        }
        Ok(send)
    }

    pub fn rtt(&self) -> std::time::Duration {
        self.conn.rtt()
    }

    pub fn remote_address(&self) -> SocketAddr {
        self.conn.remote_address()
    }

    /// Fire and forget: a packet that can't leave in time, or a closed connection, just drops it.
    pub fn send_datagram(&self, payload: Bytes) {
        let packet = match &self.datagram_prefix {
            None => payload,
            Some(prefix) => {
                let mut packet = BytesMut::with_capacity(prefix.len() + payload.len());
                packet.put_slice(prefix);
                packet.put_slice(&payload);
                packet.freeze()
            }
        };
        self.voice.send(packet);
    }

    /// The next voice packet, without any WebTransport prefix. `None` once the connection is gone.
    pub async fn read_datagram(&self) -> Option<Bytes> {
        loop {
            let packet = self.conn.read_datagram().await.ok()?;
            match &self.datagram_prefix {
                None => return Some(packet),
                // Browsers only open one session per connection, so anything else is noise.
                Some(prefix) if packet.starts_with(prefix) => return Some(packet.slice(prefix.len()..)),
                Some(_) => {}
            }
        }
    }

    pub fn close(&self, why: &[u8]) {
        self.conn.close(1u32.into(), why);
    }

    pub async fn closed(&self) {
        self.conn.closed().await;
    }
}

/// Most a connection holds of what's written to it: quinn's default.
const SEND_WINDOW: u64 = 10_000_000;
/// Least a [`Sparing`] writer lets it hold: two pieces, so there's always one to send.
const MIN_WINDOW: u64 = 32 * 1024;
/// A [`Sparing`] writer writes in pieces of at most this. quinn holds a whole piece until the last
/// of it has arrived.
const PIECE: usize = 16 * 1024;

/// Writes to a stream of `link` only what the connection can use, for big things that share the
/// stream with chat: what's written can't be overtaken any more.
///
/// A connection normally takes in megabytes ahead of what it sends, which is a minute of a slow
/// link. This keeps it to what the link needs (see [`window`]). A write waits until the other end
/// has more of what went before, and the limit is looked at again each time that happens.
pub struct Sparing<'a, W> {
    link: &'a Link,
    send: &'a mut W,
    window: u64,
}

impl<'a, W> Sparing<'a, W> {
    pub fn new(link: &'a Link, send: &'a mut W) -> Self {
        Self { link, send, window: SEND_WINDOW }
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for Sparing<'_, W> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let conn = &this.link.conn;
        let window = window(conn);
        if window != this.window {
            this.window = window;
            conn.set_send_window(window);
        }
        Pin::new(&mut *this.send).poll_write(cx, &buf[..buf.len().min(PIECE)])
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.get_mut().send).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.get_mut().send).poll_shutdown(cx)
    }
}

impl<W> Drop for Sparing<'_, W> {
    /// The window is the whole connection's: chat and video go in without waiting again.
    fn drop(&mut self) {
        self.link.conn.set_send_window(SEND_WINDOW);
    }
}

/// What `conn` should hold for the link to stay busy, in bytes.
fn window(conn: &quinn::Connection) -> u64 {
    let path = conn.stats().path;
    // Twice what can be on its way at once. After a loss, everything sent since is held until the
    // lost packet has been sent again, a round trip later, and as much again has to be ready by
    // then. Less once the round trip has grown, which means a queue is building up on the way:
    // more would only make it longer.
    let bare = conn.min_rtt() + TARGET_DELAY;
    let grown = path.rtt.as_secs_f64() / bare.as_secs_f64();
    let window = path.cwnd as f64 * (2.0 / grown).clamp(1.0, 2.0);
    (window as u64).clamp(MIN_WINDOW, SEND_WINDOW)
}

/// What a WebTransport unidirectional stream starts with (draft-ietf-webtrans-http3 §4.2).
fn uni_header(session_stream: u64) -> Vec<u8> {
    [varint(0x54), varint(session_stream)].concat()
}

/// QUIC variable-length integer (RFC 9000 §16).
fn varint(n: u64) -> Bytes {
    let mut out = BytesMut::with_capacity(8);
    match n {
        0..=0x3f => out.put_u8(n as u8),
        0x40..=0x3fff => out.put_u16(0x4000 | n as u16),
        0x4000..=0x3fff_ffff => out.put_u32(0x8000_0000 | n as u32),
        _ => out.put_u64(0xc000_0000_0000_0000 | n),
    }
    out.freeze()
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncWriteExt;

    use super::*;
    use crate::bulk::tests::connection;

    /// How much `send` takes in at once, before any of it can leave.
    fn takes(send: &mut (impl AsyncWrite + Unpin), from: &[u8]) -> usize {
        let mut cx = Context::from_waker(std::task::Waker::noop());
        let mut taken = 0;
        while taken < from.len()
            && let Poll::Ready(more) = Pin::new(&mut *send).poll_write(&mut cx, &from[taken..])
        {
            taken += more.unwrap();
        }
        taken
    }

    /// Anyone else would be slower to notice that the network is back.
    #[tokio::test]
    async fn only_an_app_that_nudges_too_is_nudged() {
        let (ours, _theirs, _endpoints) = connection().await;
        let nudges = |link: Link, version| link.nudging_with(version).voice.nudges();
        assert!(!nudges(Link::quic(ours.clone()), NUDGES_SINCE - 1));
        assert!(nudges(Link::quic(ours.clone()), NUDGES_SINCE));
        assert!(!nudges(Link::webtransport(ours, 0), NUDGES_SINCE), "a browser can't");
    }

    #[tokio::test]
    async fn a_sparing_writer_doesnt_fill_the_connection() {
        let (ours, theirs, _endpoints) = connection().await;
        let link = Link::quic(ours.clone());
        let mut send = ours.open_uni().await.unwrap();
        let data: Vec<u8> = (0..1_000_000u32).map(|n| (n / 7) as u8).collect();
        let first = takes(&mut Sparing::new(&link, &mut send), &data);
        assert!((MIN_WINDOW as usize..100_000).contains(&first), "took in {first}");
        // Whoever writes after it isn't held back.
        let second = takes(&mut send, &data[first..first + 200_000]);
        assert_eq!(second, 200_000);

        // It goes on as what went before arrives, and all of it comes.
        let rest = data[first + second..].to_vec();
        let writing = async {
            Sparing::new(&link, &mut send).write_all(&rest).await.unwrap();
            send.finish().unwrap();
        };
        let reading = async { theirs.accept_uni().await.unwrap().read_to_end(data.len()).await.unwrap() };
        let both = async { tokio::join!(writing, reading).1 };
        let got = tokio::time::timeout(std::time::Duration::from_secs(10), both).await.expect("all of it");
        assert!(got == data);
    }

    #[test]
    fn webtransport_streams_name_their_session() {
        assert_eq!(uni_header(4), [0x40, 0x54, 0x04]);
        assert_eq!(uni_header(400), [0x40, 0x54, 0x41, 0x90]);
    }

    #[test]
    fn varints_match_rfc_9000_examples() {
        assert_eq!(&varint(37)[..], [0x25]);
        assert_eq!(&varint(15_293)[..], [0x7b, 0xbd]);
        assert_eq!(&varint(494_878_333)[..], [0x9d, 0x7f, 0x3e, 0x7d]);
        assert_eq!(&varint(151_288_809_941_952_652)[..], [0xc2, 0x19, 0x7c, 0x5e, 0xff, 0x14, 0xe8, 0x8c]);
    }
}
