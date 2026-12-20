//! Live state: who's connected, where they are, and how to reach them.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use fireside_proto::{ChannelId, ServerMsg, SessionId, UserInfo};
use tokio::sync::mpsc::UnboundedSender;

struct Session {
    info: UserInfo,
    /// Outbound control messages; a writer task drains it into the control stream.
    tx: UnboundedSender<ServerMsg>,
    /// For voice datagrams.
    conn: quinn::Connection,
}

#[derive(Default)]
pub struct Hub {
    // A std mutex: every critical section is short and never awaits.
    sessions: Mutex<HashMap<SessionId, Session>>,
    next_session: AtomicU32,
}

pub enum RegisterError {
    Full,
}

/// A session pushed out by a newer connection from the same identity.
pub struct Displaced {
    pub session: SessionId,
    pub tx: UnboundedSender<ServerMsg>,
    pub conn: quinn::Connection,
}

impl Hub {
    pub fn next_session_id(&self) -> SessionId {
        self.next_session.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Adds a session and returns everyone connected (including the new user), sorted by session.
    ///
    /// If the identity is already connected, the newer connection wins: the old session is taken
    /// out and returned so the caller can tell everyone it left and close it. A client that
    /// crashed or lost its network would otherwise be locked out until the old connection timed
    /// out.
    pub fn register(
        &self,
        info: UserInfo,
        tx: UnboundedSender<ServerMsg>,
        conn: quinn::Connection,
        max_clients: usize,
    ) -> Result<(Vec<UserInfo>, Option<Displaced>), RegisterError> {
        let mut sessions = self.sessions.lock().unwrap();
        let old = sessions.iter().find(|(_, s)| s.info.uid == info.uid).map(|(id, _)| *id);
        if old.is_none() && sessions.len() >= max_clients {
            return Err(RegisterError::Full);
        }
        let displaced = old.and_then(|id| sessions.remove(&id)).map(|s| Displaced {
            session: s.info.session,
            tx: s.tx,
            conn: s.conn,
        });
        sessions.insert(info.session, Session { info, tx, conn });
        let mut users: Vec<UserInfo> = sessions.values().map(|s| s.info.clone()).collect();
        users.sort_by_key(|u| u.session);
        Ok((users, displaced))
    }

    pub fn remove(&self, session: SessionId) -> Option<UserInfo> {
        self.sessions.lock().unwrap().remove(&session).map(|s| s.info)
    }

    pub fn user(&self, session: SessionId) -> Option<UserInfo> {
        self.sessions.lock().unwrap().get(&session).map(|s| s.info.clone())
    }

    /// Applies `change` to a session's info. Returns the new info if anything changed.
    pub fn update(&self, session: SessionId, change: impl FnOnce(&mut UserInfo)) -> Option<UserInfo> {
        let mut sessions = self.sessions.lock().unwrap();
        let s = sessions.get_mut(&session)?;
        let before = s.info.clone();
        change(&mut s.info);
        (s.info != before).then(|| s.info.clone())
    }

    /// Takes everyone out of `channel` (it was deleted). Returns their new info.
    pub fn evict_channel(&self, channel: ChannelId) -> Vec<UserInfo> {
        let mut sessions = self.sessions.lock().unwrap();
        sessions
            .values_mut()
            .filter(|s| s.info.voice_channel == Some(channel))
            .map(|s| {
                s.info.voice_channel = None;
                s.info.clone()
            })
            .collect()
    }

    /// How to reach a session, for kicking it.
    pub fn handle(&self, session: SessionId) -> Option<(UnboundedSender<ServerMsg>, quinn::Connection, UserInfo)> {
        let sessions = self.sessions.lock().unwrap();
        sessions.get(&session).map(|s| (s.tx.clone(), s.conn.clone(), s.info.clone()))
    }

    /// Sends a message to every session except `except`.
    pub fn broadcast(&self, msg: &ServerMsg, except: Option<SessionId>) {
        let sessions = self.sessions.lock().unwrap();
        for (id, s) in sessions.iter() {
            if Some(*id) != except {
                let _ = s.tx.send(msg.clone());
            }
        }
    }

    /// Connections that should hear `session`: everyone else in its voice channel who isn't
    /// deafened. Empty when the sender is muted (by themselves or an admin), so a muted client
    /// can't talk by sending packets anyway.
    pub fn voice_peers(&self, session: SessionId) -> Vec<quinn::Connection> {
        let sessions = self.sessions.lock().unwrap();
        let Some(sender) = sessions.get(&session) else { return Vec::new() };
        let Some(channel) = sender.info.voice_channel else { return Vec::new() };
        if sender.info.voice.silenced() {
            return Vec::new();
        }
        sessions
            .iter()
            .filter(|(id, s)| **id != session && s.info.voice_channel == Some(channel) && !s.info.voice.deafened())
            .map(|(_, s)| s.conn.clone())
            .collect()
    }
}
