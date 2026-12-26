//! The server's ends of a client's [`bulk`] streams.
//!
//! A stream that breaks is left at that. A client that's leaving drops its ends first, and what it
//! sent on the control stream just before is still to be read. One that broke it some other way
//! only goes without.

use fireside_proto::bulk::{self, Path};
use fireside_proto::{ClientMsg, FrameError, ServerMsg};
use tokio::sync::mpsc;

type Stream<'a> = bulk::Sender<quinn::SendStream, quinn::RecvStream, Box<dyn Fn() -> Path + Send + 'a>>;

/// The stream answers go out on, opened for the first of them.
pub struct Answers<'a> {
    conn: &'a quinn::Connection,
    stream: Option<Stream<'a>>,
}

impl<'a> Answers<'a> {
    pub fn new(conn: &'a quinn::Connection) -> Self {
        Self { conn, stream: None }
    }

    /// Sends `msg` once the client has taken enough of what went before.
    pub async fn send(&mut self, msg: &ServerMsg) {
        if let Err(e) = self.try_send(msg).await {
            tracing::debug!(remote = %self.conn.remote_address(), "sending on the bulk stream: {e:#}");
        }
    }

    async fn try_send(&mut self, msg: &ServerMsg) -> anyhow::Result<()> {
        let stream = match &mut self.stream {
            Some(stream) => stream,
            None => {
                let conn = self.conn;
                let (data, reports) = conn.open_bi().await?;
                data.set_priority(bulk::PRIORITY)?;
                let path = move || {
                    let path = conn.stats().path;
                    Path { rtt: path.rtt, cwnd: path.cwnd }
                };
                self.stream.insert(bulk::Sender::start(data, reports, Box::new(path) as _).await?)
            }
        };
        Ok(stream.send(msg).await?)
    }
}

/// Passes on what comes over the client's bulk stream, the first it opens. Reads no further ahead
/// than `out` has room, so a client is held back to what's being dealt with.
pub async fn receive(conn: &quinn::Connection, out: mpsc::Sender<Result<ClientMsg, FrameError>>) {
    let received = async {
        let (reports, data) = conn.accept_bi().await?;
        let Some(mut stream) = bulk::Receiver::accept(data, reports).await? else {
            anyhow::bail!("not a bulk stream");
        };
        while let Ok(room) = out.reserve().await {
            let msg = match stream.next().await {
                Err(FrameError::Closed) => return Ok(()),
                Err(e) if !matches!(e, FrameError::Unknown(_)) => return Err(e.into()),
                msg => msg,
            };
            room.send(msg);
        }
        Ok(())
    };
    if let Err(e) = received.await {
        tracing::debug!(remote = %conn.remote_address(), "a client's bulk stream: {e:#}");
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use fireside_identity::Identity;
    use fireside_proto::attachment::CHUNK;
    use fireside_proto::{
        ALPN, AdminAction, AttachmentId, ChannelId, EVERYONE_ROLE, PROTOCOL_VERSION, Permissions, TLS_SERVER_NAME,
        UploadTarget, read_frame, write_frame,
    };
    use tokio::time::timeout;

    use super::*;
    use crate::conn::tests::{Device, Server, bytes, general, server};
    use crate::link::Link;

    const SOON: Duration = Duration::from_secs(10);
    type Incoming = bulk::Receiver<quinn::RecvStream, quinn::SendStream>;

    /// The two ends of a QUIC connection on this machine.
    pub(crate) async fn connection() -> (quinn::Connection, quinn::Connection, [quinn::Endpoint; 2]) {
        let mut tag = [0u8; 8];
        getrandom::fill(&mut tag).unwrap();
        let dir = std::env::temp_dir().join(format!("fireside-bulk-test-{}", hex::encode(tag)));
        std::fs::create_dir_all(&dir).unwrap();
        let tls = crate::tls::load_or_create(&dir).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let local = "127.0.0.1:0".parse().unwrap();
        let config = crate::tls::quic_server_config(&tls, None).unwrap();
        let listener = quinn::Endpoint::server(config, local).unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(tls.cert).unwrap();
        let mut crypto = rustls::ClientConfig::builder_with_provider(crate::tls::provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        crypto.alpn_protocols = vec![ALPN.to_vec()];
        let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(crypto).unwrap();
        let config = quinn::ClientConfig::new(Arc::new(crypto));
        let caller = quinn::Endpoint::client(local).unwrap();
        let calling = caller.connect_with(config, listener.local_addr().unwrap(), TLS_SERVER_NAME).unwrap();
        let (client, server) = tokio::join!(calling, async { listener.accept().await.unwrap().await });
        (server.unwrap(), client.unwrap(), [listener, caller])
    }

    /// A signed-in client, as raw streams.
    struct Peer {
        conn: quinn::Connection,
        send: quinn::SendStream,
        recv: quinn::RecvStream,
        _endpoints: [quinn::Endpoint; 2],
    }

    impl Peer {
        async fn join(s: &Server, version: u32) -> Self {
            let (theirs, conn, endpoints) = connection().await;
            let identity = Identity::generate("ash").unwrap();
            let keying = b"what the signature covers";
            let hello = ClientMsg::Hello {
                version,
                public_key: identity.public_key(),
                counter: identity.counter(),
                nickname: "ash".into(),
                avatar: None,
                signature: identity.sign_session(keying).to_vec(),
                privilege_key: None,
                profile: Default::default(),
                sign_in: None,
            };
            let (mut send, recv) = conn.open_bi().await.unwrap();
            // The stream is there once something is on it.
            write_frame(&mut send, &hello).await.unwrap();
            let ctx = s.ctx.clone();
            tokio::spawn(async move {
                let (send, mut recv) = theirs.accept_bi().await.unwrap();
                let hello = read_frame(&mut recv).await.unwrap();
                crate::conn::session(Link::quic(theirs), send, recv, hello, keying, ctx).await
            });
            let mut peer = Self { conn, send, recv, _endpoints: endpoints };
            peer.hear(|m| matches!(m, ServerMsg::Welcome { .. }).then_some(())).await;
            peer
        }

        async fn say(&mut self, msg: ClientMsg) {
            write_frame(&mut self.send, &msg).await.unwrap();
        }

        /// The first message on the control stream that `pick` accepts.
        async fn hear<T>(&mut self, mut pick: impl FnMut(ServerMsg) -> Option<T>) -> T {
            let heard = async {
                loop {
                    if let Some(found) = pick(read_frame(&mut self.recv).await.unwrap()) {
                        return found;
                    }
                }
            };
            timeout(SOON, heard).await.expect("the server says so")
        }

        async fn error(&mut self) -> String {
            self.hear(|m| if let ServerMsg::Error { message } = m { Some(message) } else { None }).await
        }

        /// How much of upload `id` the server says it has.
        async fn progress(&mut self, id: AttachmentId) -> u64 {
            self.hear(|m| match m {
                ServerMsg::UploadProgress { id: got, received } => {
                    assert_eq!(got, id);
                    Some(received)
                }
                ServerMsg::UploadRefused { reason, .. } => panic!("{reason}"),
                _ => None,
            })
            .await
        }

        async fn upload_stream(&self) -> Stream<'static> {
            let (data, reports) = self.conn.open_bi().await.unwrap();
            let path = || Path { rtt: Duration::from_millis(1), cwnd: 1 << 20 };
            bulk::Sender::start(data, reports, Box::new(path) as _).await.unwrap()
        }

        /// The stream the server opened.
        async fn answers(&self) -> Incoming {
            let (reports, data) = timeout(SOON, self.conn.accept_bi()).await.expect("a second stream").unwrap();
            assert_eq!(data.id().index(), 0, "the first the server opened");
            bulk::Receiver::accept(data, reports).await.unwrap().expect("a bulk stream")
        }
    }

    fn start(id: AttachmentId, channel: ChannelId, size: usize) -> ClientMsg {
        let target = UploadTarget::Channel(channel);
        ClientMsg::StartUpload {
            id,
            target,
            name: "a.bin".into(),
            media_type: String::new(),
            size: size as u64,
            preview_of: None,
        }
    }

    fn text(channel: ChannelId, attachments: Vec<AttachmentId>) -> ClientMsg {
        let (pings, role_pings, reply_to) = (vec![], vec![], None);
        ClientMsg::SendText { channel, body: "look".into(), pings, role_pings, reply_to, attachments }
    }

    /// A file on a message in `channel`, posted by someone else.
    async fn posted(s: &Server, channel: ChannelId, id: AttachmentId, file: &[u8]) {
        let mut bo = Device::connect(&s.ctx, "bo", false).await;
        bo.send(start(id, channel, file.len())).await;
        for data in file.chunks(CHUNK) {
            bo.send(ClientMsg::UploadChunk { id, data: data.to_vec() }).await;
        }
        bo.send(text(channel, vec![id])).await;
        bo.disconnect();
    }

    #[tokio::test]
    async fn a_client_before_bulk_streams_gets_everything_on_the_control_stream() {
        let s = server().await;
        let channel = general(&s.ctx);
        let (theirs, own) = (AttachmentId([1; 16]), AttachmentId([2; 16]));
        posted(&s, channel, theirs, b"file").await;
        let mut ash = Peer::join(&s, bulk::SINCE - 1).await;
        ash.say(ClientMsg::FetchAttachment { id: theirs, offset: 0 }).await;
        let data = ash.hear(|m| if let ServerMsg::AttachmentChunk { data, .. } = m { Some(data) } else { None }).await;
        assert_eq!(data, b"file");
        ash.say(start(own, channel, 3)).await;
        assert_eq!(ash.progress(own).await, 0);
        ash.say(ClientMsg::UploadChunk { id: own, data: b"new".to_vec() }).await;
        assert_eq!(ash.progress(own).await, 3);
        assert!(timeout(Duration::from_millis(200), ash.conn.accept_bi()).await.is_err(), "no other stream");
    }

    #[tokio::test]
    async fn fetches_are_answered_in_order_apart_from_the_chat() {
        let s = server().await;
        let channel = general(&s.ctx);
        let id = AttachmentId([1; 16]);
        let file = bytes(CHUNK * 40 + 5);
        posted(&s, channel, id, &file).await;
        let mut ash = Peer::join(&s, PROTOCOL_VERSION).await;
        for offset in (0..file.len()).step_by(CHUNK) {
            ash.say(ClientMsg::FetchAttachment { id, offset: offset as u64 }).await;
        }
        ash.say(ClientMsg::FetchImage { hash: [9; 32] }).await;
        ash.say(ClientMsg::FetchSound { hash: [9; 32] }).await;
        // None of it read yet, and the chat goes on.
        let mut answers = ash.answers().await;
        ash.say(ClientMsg::Challenge).await;
        assert_eq!(ash.error().await, "already authenticated");
        ash.say(text(channel, vec![])).await;
        ash.hear(|m| matches!(m, ServerMsg::Text(_)).then_some(())).await;

        // The file's pieces in order, and the others, which don't wait for all of it.
        let (mut got, mut others) = (Vec::new(), Vec::new());
        while got.len() < file.len() {
            match timeout(SOON, answers.next()).await.expect("the next piece").unwrap() {
                ServerMsg::AttachmentChunk { offset, data, .. } => {
                    assert_eq!(offset, got.len() as u64);
                    got.extend(data);
                }
                other => others.push(other),
            }
        }
        assert_eq!(got, file);
        let hash = [9; 32];
        assert_eq!(others, [ServerMsg::ImageUnavailable { hash }, ServerMsg::SoundClip { hash, bytes: None }]);
    }

    #[tokio::test]
    async fn access_that_goes_while_pieces_wait_is_gone_for_those() {
        let s = server().await;
        let channel = general(&s.ctx);
        let id = AttachmentId([1; 16]);
        let pieces = 60;
        posted(&s, channel, id, &bytes(CHUNK * pieces)).await;
        let mut ash = Peer::join(&s, PROTOCOL_VERSION).await;
        for n in 0..pieces {
            ash.say(ClientMsg::FetchAttachment { id, offset: (n * CHUNK) as u64 }).await;
        }
        // The first few are on their way, and the rest wait for ash to read them.
        let mut answers = ash.answers().await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let change = Permissions::VIEW_CHANNELS;
        let (role, allow) = (EVERYONE_ROLE, Permissions::NONE);
        admin
            .send(ClientMsg::Admin(AdminAction::SetChannelOverwrite { channel, role, change, allow, deny: change }))
            .await;
        let mut had = 0;
        for _ in 0..pieces {
            match timeout(SOON, answers.next()).await.expect("an answer to each").unwrap() {
                ServerMsg::AttachmentChunk { .. } => had += 1,
                ServerMsg::AttachmentUnavailable { .. } => break,
                other => panic!("{other:?}"),
            }
        }
        assert!(had < pieces / 2, "{had} of {pieces} pieces still came");
        for _ in had + 1..pieces {
            assert_eq!(answers.next::<ServerMsg>().await.unwrap(), ServerMsg::AttachmentUnavailable { id });
        }
    }

    #[tokio::test]
    async fn on_one_stream_chat_passes_the_pictures_that_wait() {
        let s = server().await;
        let channel = general(&s.ctx);
        let mut pictures = Vec::new();
        for n in 0..30 {
            let picture = vec![n; fireside_proto::MAX_IMAGE_BYTES];
            let hash = fireside_proto::image::hash(&picture);
            s.ctx.db.put_image(&hash, &picture).await.unwrap();
            pictures.push(hash);
        }
        let mut ash = Peer::join(&s, bulk::SINCE - 1).await;
        for &hash in &pictures {
            ash.say(ClientMsg::FetchImage { hash }).await;
        }
        // As much as goes in while Ash reads none of it.
        tokio::time::sleep(Duration::from_millis(500)).await;

        // It holds up nobody else.
        let mut bo = Peer::join(&s, bulk::SINCE - 1).await;
        bo.say(ClientMsg::FetchImage { hash: pictures[29] }).await;
        bo.hear(|m| matches!(m, ServerMsg::Image { .. }).then_some(())).await;
        bo.say(text(channel, vec![])).await;
        bo.hear(|m| matches!(m, ServerMsg::Text(_)).then_some(())).await;

        // The message is behind only what Ash's own end took in, a megabyte or so, and the picture
        // that didn't fit in it any more.
        let mut before = 0;
        ash.hear(|m| match m {
            ServerMsg::Image { .. } => {
                before += 1;
                None
            }
            ServerMsg::Text(_) => Some(()),
            _ => None,
        })
        .await;
        assert!(before <= 4, "behind {before} pictures");
        // All of them come.
        for _ in before..pictures.len() {
            ash.hear(|m| matches!(m, ServerMsg::Image { .. }).then_some(())).await;
        }
    }

    #[tokio::test]
    async fn uploads_come_in_and_can_start_over() {
        let s = server().await;
        let channel = general(&s.ctx);
        let id = AttachmentId([2; 16]);
        let file = bytes(CHUNK * 3 + 9);
        let mut ash = Peer::join(&s, PROTOCOL_VERSION).await;
        let mut uploads = ash.upload_stream().await;
        // Given up on with pieces still on their way, and sent again at once under the same id.
        uploads.send(&start(id, channel, file.len())).await.unwrap();
        for data in file.chunks(CHUNK).take(2) {
            uploads.send(&ClientMsg::UploadChunk { id, data: data.to_vec() }).await.unwrap();
        }
        uploads.send(&ClientMsg::CancelUpload { id }).await.unwrap();
        uploads.send(&start(id, channel, file.len())).await.unwrap();
        for data in file.chunks(CHUNK) {
            uploads.send(&ClientMsg::UploadChunk { id, data: data.to_vec() }).await.unwrap();
        }
        let mut heard = Vec::new();
        while heard.last() != Some(&(file.len() as u64)) {
            heard.push(ash.progress(id).await);
        }
        let chunk = CHUNK as u64;
        assert_eq!(heard, [0, chunk, 2 * chunk, 0, chunk, 2 * chunk, 3 * chunk, file.len() as u64]);

        // Confirmed, so a message on the other stream can name it.
        ash.say(text(channel, vec![id])).await;
        let message = ash.hear(|m| if let ServerMsg::Text(m) = m { Some(m) } else { None }).await;
        assert_eq!(message.attachments[0].size, file.len() as u64);
        let mut got = Vec::new();
        for offset in (0..file.len()).step_by(CHUNK) {
            ash.say(ClientMsg::FetchAttachment { id, offset: offset as u64 }).await;
        }
        let mut answers = ash.answers().await;
        while got.len() < file.len() {
            let ServerMsg::AttachmentChunk { data, .. } = answers.next().await.unwrap() else { panic!("no piece") };
            got.extend(data);
        }
        assert_eq!(got, file);
    }

    #[tokio::test]
    async fn a_client_that_reads_nothing_is_still_cut_off() {
        let s = server().await;
        let channel = general(&s.ctx);
        let id = AttachmentId([1; 16]);
        posted(&s, channel, id, &bytes(CHUNK)).await;
        let mut ash = Peer::join(&s, PROTOCOL_VERSION).await;
        // More fetches than may wait, so the server stops taking requests: nobody reads the answers.
        let asking = async {
            loop {
                ash.say(ClientMsg::FetchAttachment { id, offset: 0 }).await;
            }
        };
        let _ = timeout(Duration::from_secs(1), asking).await;
        // Everyone else's messages pile up.
        let big = ServerMsg::Image { hash: [0; 32], bytes: vec![0; fireside_proto::MAX_IMAGE_BYTES] };
        let flood = async {
            while ash.conn.close_reason().is_none() {
                s.ctx.hub.broadcast(&big);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        timeout(SOON, flood).await.expect("cut off");
    }

    #[tokio::test]
    async fn what_was_said_just_before_leaving_is_heard() {
        let s = server().await;
        let channel = general(&s.ctx);
        let id = AttachmentId([1; 16]);
        posted(&s, channel, id, &bytes(CHUNK * 8)).await;
        let mut misty = Device::connect(&s.ctx, "misty", false).await;
        let mut ash = Peer::join(&s, PROTOCOL_VERSION).await;
        // Transfers under way in both directions, dropped in the middle.
        for n in 0..8 {
            ash.say(ClientMsg::FetchAttachment { id, offset: (n * CHUNK) as u64 }).await;
        }
        let answers = ash.answers().await;
        let (mut data, _reports) = ash.conn.open_bi().await.unwrap();
        data.write_all(&[bulk::STREAM_BULK, 0, 0, 1, 0, 7]).await.unwrap();
        misty.received();
        drop((answers, data));
        tokio::time::sleep(Duration::from_millis(200)).await;
        ash.say(text(channel, vec![])).await;
        ash.send.finish().unwrap();
        let heard = async {
            while !misty.received().iter().any(|m| matches!(m, ServerMsg::Text(_))) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        timeout(SOON, heard).await.expect("the message is passed on");
    }
}
