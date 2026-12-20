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
    AlreadyConnected,
    Full,
}

impl Hub {
    pub fn next_session_id(&self) -> SessionId {
        self.next_session.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Adds a session and returns everyone already connected (including the new user last).
    pub fn register(
        &self,
        info: UserInfo,
        tx: UnboundedSender<ServerMsg>,
        conn: quinn::Connection,
        max_clients: usize,
    ) -> Result<Vec<UserInfo>, RegisterError> {
        let mut sessions = self.sessions.lock().unwrap();
        if sessions.values().any(|s| s.info.uid == info.uid) {
            return Err(RegisterError::AlreadyConnected);
        }
        if sessions.len() >= max_clients {
            return Err(RegisterError::Full);
        }
        sessions.insert(info.session, Session { info, tx, conn });
        let mut users: Vec<UserInfo> = sessions.values().map(|s| s.info.clone()).collect();
        users.sort_by_key(|u| u.session);
        Ok(users)
    }

    pub fn remove(&self, session: SessionId) -> Option<UserInfo> {
        self.sessions.lock().unwrap().remove(&session).map(|s| s.info)
    }

    pub fn user(&self, session: SessionId) -> Option<UserInfo> {
        self.sessions.lock().unwrap().get(&session).map(|s| s.info.clone())
    }

    pub fn set_voice(&self, session: SessionId, channel: Option<ChannelId>) -> bool {
        let mut sessions = self.sessions.lock().unwrap();
        match sessions.get_mut(&session) {
            Some(s) if s.info.voice_channel != channel => {
                s.info.voice_channel = channel;
                true
            }
            _ => false,
        }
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

    /// Connections of everyone else in `session`'s voice channel.
    pub fn voice_peers(&self, session: SessionId) -> Vec<quinn::Connection> {
        let sessions = self.sessions.lock().unwrap();
        let Some(channel) = sessions.get(&session).and_then(|s| s.info.voice_channel) else {
            return Vec::new();
        };
        sessions
            .iter()
            .filter(|(id, s)| **id != session && s.info.voice_channel == Some(channel))
            .map(|(_, s)| s.conn.clone())
            .collect()
    }
}
