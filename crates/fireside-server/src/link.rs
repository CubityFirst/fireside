//! The connection under a session: a native QUIC connection, or a browser's WebTransport
//! session riding on one.

use std::net::SocketAddr;

use bytes::{BufMut, Bytes, BytesMut};
use fireside_net::VoiceLink;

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
    use super::{uni_header, varint};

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
