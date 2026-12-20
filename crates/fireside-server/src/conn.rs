//! One client connection: handshake, then control messages and voice relay.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use bytes::Bytes;
use fireside_identity::PublicIdentity;
use fireside_proto::{
    AUTH_EXPORTER_LABEL, AUTH_EXPORTER_LEN, ChannelKind, ClientMsg, MAX_TEXT_LEN, PROTOCOL_VERSION, RejectReason,
    ServerInfo, ServerMsg, SessionId, UserInfo, clean_nickname, read_frame, voice, write_frame,
};
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::Ctx;
use crate::hub::RegisterError;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn handle(incoming: quinn::Incoming, ctx: Arc<Ctx>) -> anyhow::Result<()> {
    let conn = incoming.await.context("QUIC handshake")?;
    let remote = conn.remote_address();
    let (mut send, mut recv) = timeout(HANDSHAKE_TIMEOUT, conn.accept_bi()).await.context("no control stream")??;
    let hello: ClientMsg = timeout(HANDSHAKE_TIMEOUT, read_frame(&mut recv)).await.context("no hello")??;
    let ClientMsg::Hello { version, public_key, counter, nickname, signature, privilege_key } = hello else {
        bail!("first message wasn't Hello");
    };

    // Everything below either rejects with a reason or ends in Welcome.
    macro_rules! reject {
        ($reason:expr) => {
            return reject(&mut send, &conn, $reason).await
        };
    }

    if version != PROTOCOL_VERSION {
        reject!(RejectReason::VersionMismatch { server: PROTOCOL_VERSION });
    }
    let Some(nickname) = clean_nickname(&nickname) else {
        reject!(RejectReason::InvalidNickname);
    };
    let Ok(identity) = PublicIdentity::new(&public_key, counter) else {
        reject!(RejectReason::BadSignature);
    };
    let mut keying = [0u8; AUTH_EXPORTER_LEN];
    conn.export_keying_material(&mut keying, AUTH_EXPORTER_LABEL, b"")
        .map_err(|_| anyhow::anyhow!("TLS keying material export failed"))?;
    if identity.verify_session(&keying, &signature).is_err() {
        reject!(RejectReason::BadSignature);
    }
    let level = identity.security_level();
    if level < ctx.config.min_security_level {
        reject!(RejectReason::SecurityLevelTooLow { required: ctx.config.min_security_level, have: level });
    }

    let uid = identity.uid().to_string();
    if let Some(reason) = ctx.db.upsert_user(&uid, &public_key, &nickname).await? {
        reject!(RejectReason::Banned { reason });
    }
    if let Some(token) = privilege_key.filter(|t| !t.trim().is_empty()) {
        match ctx.db.redeem_privilege_key(&token, &uid).await? {
            Some(group) => tracing::info!(%uid, "redeemed privilege key for group '{group}'"),
            None => tracing::info!(%uid, "privilege key was invalid or already used"),
        }
    }
    let groups = ctx.db.groups(&uid).await?;

    let session = ctx.hub.next_session_id();
    let me =
        UserInfo { session, uid: uid.clone(), nickname: nickname.clone(), groups: groups.clone(), voice_channel: None };
    let (tx, mut rx) = mpsc::unbounded_channel::<ServerMsg>();
    let users = match ctx.hub.register(me.clone(), tx.clone(), conn.clone(), ctx.config.max_clients) {
        Ok(users) => users,
        Err(RegisterError::AlreadyConnected) => reject!(RejectReason::AlreadyConnected),
        Err(RegisterError::Full) => reject!(RejectReason::ServerFull),
    };

    let welcome = ServerMsg::Welcome {
        session,
        server: ServerInfo {
            name: ctx.config.name.clone(),
            motd: ctx.config.motd.clone(),
            min_security_level: ctx.config.min_security_level,
        },
        groups,
        channels: ctx.db.channels().await?,
        users,
    };
    // Welcome goes through the queue so it's guaranteed to precede any broadcast.
    let _ = tx.send(welcome);
    ctx.hub.broadcast(&ServerMsg::UserJoined(me), Some(session));
    tracing::info!(%remote, %uid, session, "{nickname} connected (security level {level})");

    // Writer: drains the outbound queue into the control stream.
    let writer = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if write_frame(&mut send, &msg).await.is_err() {
                break;
            }
        }
    });
    // Voice: forward each datagram to the sender's voice channel.
    let voice_task = tokio::spawn({
        let (conn, ctx) = (conn.clone(), ctx.clone());
        async move {
            while let Ok(packet) = conn.read_datagram().await {
                if voice::decode_outgoing(&packet).is_none() || packet.len() > 2 + voice::MAX_OPUS_PAYLOAD {
                    continue;
                }
                let relayed = Bytes::from(voice::relay(session, &packet));
                for peer in ctx.hub.voice_peers(session) {
                    // Datagrams are fire-and-forget: a full buffer just drops the packet.
                    let _ = peer.send_datagram(relayed.clone());
                }
            }
        }
    });

    let result = control_loop(&mut recv, session, &uid, &nickname, &tx, &ctx).await;

    voice_task.abort();
    drop(tx);
    if ctx.hub.remove(session).is_some() {
        ctx.hub.broadcast(&ServerMsg::UserLeft { session }, None);
    }
    writer.abort();
    tracing::info!(%uid, session, "{nickname} disconnected");
    result
}

async fn control_loop(
    recv: &mut quinn::RecvStream,
    session: SessionId,
    uid: &str,
    nickname: &str,
    tx: &mpsc::UnboundedSender<ServerMsg>,
    ctx: &Ctx,
) -> anyhow::Result<()> {
    let error = |message: &str| {
        let _ = tx.send(ServerMsg::Error { message: message.to_owned() });
    };
    loop {
        let msg: ClientMsg = match read_frame(recv).await {
            Ok(msg) => msg,
            Err(fireside_proto::FrameError::Closed) => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        match msg {
            ClientMsg::Hello { .. } => error("already authenticated"),
            ClientMsg::JoinVoice { channel } => {
                if ctx.db.channel_kind(channel).await? != Some(ChannelKind::Voice) {
                    error("not a voice channel");
                } else if ctx.hub.set_voice(session, Some(channel)) {
                    ctx.hub.broadcast(&ServerMsg::UserMoved { session, voice_channel: Some(channel) }, None);
                }
            }
            ClientMsg::LeaveVoice => {
                if ctx.hub.set_voice(session, None) {
                    ctx.hub.broadcast(&ServerMsg::UserMoved { session, voice_channel: None }, None);
                }
            }
            ClientMsg::SendText { channel, body } => {
                let body = body.trim();
                if body.is_empty() || body.len() > MAX_TEXT_LEN {
                    error("message is empty or too long");
                } else if ctx.db.channel_kind(channel).await? != Some(ChannelKind::Text) {
                    error("not a text channel");
                } else {
                    let message = ctx.db.insert_message(channel, uid, nickname, body).await?;
                    ctx.hub.broadcast(&ServerMsg::Text(message), None);
                }
            }
            ClientMsg::FetchHistory { channel } => {
                let messages = ctx.db.history(channel).await?;
                let _ = tx.send(ServerMsg::History { channel, messages });
            }
        }
    }
}

async fn reject(send: &mut quinn::SendStream, conn: &quinn::Connection, reason: RejectReason) -> anyhow::Result<()> {
    tracing::info!(remote = %conn.remote_address(), "rejected: {reason}");
    let _ = write_frame(send, &ServerMsg::Rejected(reason)).await;
    let _ = send.finish();
    // Give the frame time to arrive before the connection drops.
    let _ = timeout(Duration::from_secs(2), conn.closed()).await;
    Ok(())
}
