//! The connection under a session: a native QUIC connection, or a browser's WebTransport
//! session riding on one.

use std::net::SocketAddr;

use bytes::{BufMut, Bytes, BytesMut};

#[derive(Clone)]
pub struct Link {
    conn: quinn::Connection,
    /// WebTransport datagrams start with the session's quarter stream ID (a QUIC varint). Native
    /// connections send voice packets bare.
    datagram_prefix: Option<Bytes>,
}

impl Link {
    pub fn quic(conn: quinn::Connection) -> Self {
        Self { conn, datagram_prefix: None }
    }

    /// `session_stream` is the ID of the stream that carried the WebTransport CONNECT request.
    pub fn webtransport(conn: quinn::Connection, session_stream: u64) -> Self {
        Self { conn, datagram_prefix: Some(varint(session_stream / 4)) }
    }

    pub fn is_web(&self) -> bool {
        self.datagram_prefix.is_some()
    }

    /// The bare QUIC connection, for native clients only. Screen share frames ride on QUIC
    /// streams of their own, which browsers can't take yet.
    pub fn native(&self) -> Option<&quinn::Connection> {
        (!self.is_web()).then_some(&self.conn)
    }

    pub fn remote_address(&self) -> SocketAddr {
        self.conn.remote_address()
    }

    /// Fire and forget: a full buffer or a closed connection just drops the packet.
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
        let _ = self.conn.send_datagram(packet);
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
    use super::varint;

    #[test]
    fn varints_match_rfc_9000_examples() {
        assert_eq!(&varint(37)[..], [0x25]);
        assert_eq!(&varint(15_293)[..], [0x7b, 0xbd]);
        assert_eq!(&varint(494_878_333)[..], [0x9d, 0x7f, 0x3e, 0x7d]);
        assert_eq!(&varint(151_288_809_941_952_652)[..], [0xc2, 0x19, 0x7c, 0x5e, 0xff, 0x14, 0xe8, 0x8c]);
    }
}
