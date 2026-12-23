//! The IRC gateway: lets ordinary IRC clients (WeeChat, irssi, HexChat, The Lounge, Halloy, ...)
//! use a server's text channels alongside Fireside users. Off unless `[irc] enabled = true`.
//!
//! Each IRC connection becomes an ordinary session in the [`Hub`](crate::hub::Hub): it receives
//! the same [`ServerMsg`](fireside_proto::ServerMsg) broadcasts as a Fireside client and turns
//! them into IRC lines, and it turns IRC commands into [`ClientMsg`](fireside_proto::ClientMsg)s
//! for the same [`Client`](crate::conn::Client) handler, so permissions, limits and storage are
//! shared. What maps:
//!
//! - text channels are `#channels` (voice channels and their chats aren't shown); topics are TOPIC
//! - everyone connected is in every channel, as Fireside has no per-channel membership; PART only
//!   hides a channel for that IRC connection
//! - nicknames are made IRC-safe and unique ([`names`]); the real one is the "real name"
//! - people with the Administrator permission show as `@`; KICK (from the whole server, as in
//!   Fireside), banning with `MODE +b` and setting topics need the matching permissions
//! - `nick:` and `@nick` ping people, and `@Role` pings roles, as from the app
//! - markdown becomes IRC formatting and back ([`text`]); control characters typed in the app are
//!   left out, and one message is at most [`text::MAX_LINES`] lines
//! - `draft/chathistory` serves channel history (every message has a stable `msgid`: its id); a
//!   nickname's history is empty, as direct messages are end-to-end encrypted and only kept until
//!   delivered
//! - `draft/message-edit` edits your own messages (one IRC line long) and shows everyone's edits;
//!   clients without it get a NOTICE with the new text
//! - `draft/read-marker` read markers are per identity, shared by all of its IRC connections
//!   ([`Peers`] carries changes between them) and, for channels, with the Fireside app (see
//!   [`crate::reads`])
//! - reactions are `TAGMSG`s with `+draft/react` (`+draft/unreact` takes one back) and
//!   `+draft/reply` naming the message, both ways, for clients with `message-tags`; the server's
//!   emoji are `:name:`. Clients without it don't see reactions, and history doesn't replay them
//!
//! Signing in needs an IRC password made with `fireside-server irc password <user>`, sent with
//! SASL PLAIN or as the server password. The identity must have connected from the Fireside app
//! at least once, so the server knows its security level.

mod command;
mod line;
mod names;
mod session;
pub mod store;
mod text;
mod tls;

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

use crate::Ctx;

const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Starts the IRC listeners if the config turns them on.
pub async fn start(ctx: &Arc<Ctx>, data: &Path) -> anyhow::Result<()> {
    let (config, host) = {
        let config = ctx.config();
        (config.irc.clone(), config.public_host())
    };
    if !config.enabled {
        return Ok(());
    }
    let acceptor = tls::acceptor(&config, data, host)?;
    let limits = Arc::new(Limits::default());

    let listener = TcpListener::bind(config.tls_bind)
        .await
        .with_context(|| format!("binding IRC (TLS) on tcp/{}", config.tls_bind))?;
    tracing::info!("IRC listening on tcp/{} (TLS)", config.tls_bind);
    tokio::spawn(accept(listener, Some(acceptor), ctx.clone(), limits.clone()));

    if let Some(addr) = config.plain_bind {
        let listener =
            TcpListener::bind(addr).await.with_context(|| format!("binding IRC (plaintext) on tcp/{addr}"))?;
        tracing::warn!("IRC listening on tcp/{addr} without TLS; it only accepts passwords from this machine");
        tokio::spawn(accept(listener, None, ctx.clone(), limits));
    }
    Ok(())
}

async fn accept(listener: TcpListener, tls: Option<TlsAcceptor>, ctx: Arc<Ctx>, limits: Arc<Limits>) {
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                // Usually running out of file descriptors; don't spin.
                tracing::warn!("IRC accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            }
        };
        let (per_ip, total) = {
            let config = ctx.config();
            (config.irc.max_connections_per_ip, config.max_clients + 32)
        };
        let Some(slot) = limits.take(peer.ip(), per_ip, total) else {
            tracing::debug!(%peer, "IRC connection refused: too many connections");
            continue;
        };
        let _ = stream.set_nodelay(true);
        let (tls, ctx) = (tls.clone(), ctx.clone());
        tokio::spawn(async move {
            let _slot = slot;
            let result = match tls {
                Some(tls) => match tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, tls.accept(stream)).await {
                    Ok(Ok(stream)) => session::run(stream, peer, true, ctx).await,
                    Ok(Err(e)) => Err(anyhow::Error::new(e).context("TLS handshake")),
                    Err(_) => Err(anyhow::anyhow!("TLS handshake timed out")),
                },
                None => session::run(stream, peer, false, ctx).await,
            };
            if let Err(e) = result {
                crate::log_ended("IRC connection", peer, &e);
            }
        });
    }
}

/// Open IRC connections, per IP and in total.
#[derive(Default)]
struct Limits {
    open: Mutex<HashMap<IpAddr, usize>>,
}

impl Limits {
    fn take(self: &Arc<Self>, ip: IpAddr, per_ip: usize, total: usize) -> Option<Slot> {
        let mut open = self.open.lock().unwrap();
        let count = open.get(&ip).copied().unwrap_or(0);
        // A TLS proxy or bouncer on this machine carries many people, so it isn't held to the
        // per-IP limit.
        if (count >= per_ip && !ip.is_loopback()) || open.values().sum::<usize>() >= total {
            return None;
        }
        open.insert(ip, count + 1);
        Some(Slot { limits: self.clone(), ip })
    }
}

/// Gives the connection back to [`Limits`] when dropped.
struct Slot {
    limits: Arc<Limits>,
    ip: IpAddr,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut open = self.limits.open.lock().unwrap();
        if let Some(count) = open.get_mut(&self.ip) {
            *count -= 1;
            if *count == 0 {
                open.remove(&self.ip);
            }
        }
    }
}

/// What an identity's IRC connections are told by each other, and by its app. Stays inside the
/// server: the Fireside protocol doesn't carry it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Note {
    /// The identity's read marker for a target moved (Unix ms).
    ReadMarker { target: Target, ms: i64 },
}

/// A channel or a person, independent of the names one connection shows them by.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Target {
    Channel(fireside_proto::ChannelId),
    User(String),
}

impl Target {
    /// The key read markers are stored under.
    pub fn key(&self) -> String {
        match self {
            Self::Channel(id) => format!("c:{id}"),
            Self::User(uid) => format!("u:{uid}"),
        }
    }
}

/// The IRC connections signed in, by session, so one can reach the others of its identity.
#[derive(Default)]
pub struct Peers {
    sessions: Mutex<HashMap<fireside_proto::SessionId, (String, tokio::sync::mpsc::UnboundedSender<Note>)>>,
}

impl Peers {
    fn add(&self, session: fireside_proto::SessionId, uid: &str) -> tokio::sync::mpsc::UnboundedReceiver<Note> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        self.sessions.lock().unwrap().insert(session, (uid.to_owned(), tx));
        rx
    }

    fn remove(&self, session: fireside_proto::SessionId) {
        self.sessions.lock().unwrap().remove(&session);
    }

    /// Sends `note` to every IRC connection of `uid` but `except`.
    pub fn notify(&self, uid: &str, except: fireside_proto::SessionId, note: &Note) {
        for (session, (owner, tx)) in self.sessions.lock().unwrap().iter() {
            if owner == uid && *session != except {
                let _ = tx.send(note.clone());
            }
        }
    }
}

/// True if an IRC password may be sent over this connection: TLS, or plaintext from this machine.
fn may_send_password(secure: bool, peer: SocketAddr) -> bool {
    secure || peer.ip().is_loopback()
}

/// Unix seconds as UTC, for the command line.
pub fn format_time(secs: i64) -> String {
    let stamp = text::server_time(secs);
    format!("{} {} UTC", &stamp[..10], &stamp[11..16])
}
