//! Live state: who's connected, where they are, and how to reach them.
//!
//! One identity may be connected several times at once (phone, PC, an IRC client), each its own
//! session. What belongs to the identity (nickname, avatar, profile, groups, server mute and
//! deafen) is kept the same on all of its sessions; voice is per session, and only one session
//! per identity is in voice at a time.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use fireside_proto::{ChannelId, Permissions, Role, RoleId, ServerMsg, SessionId, UserInfo};
use tokio::sync::mpsc::UnboundedSender;

use crate::link::Link;

struct Session {
    info: UserInfo,
    /// Outbound control messages; a writer task drains it into the control stream.
    tx: UnboundedSender<ServerMsg>,
    /// For voice datagrams and closing. `None` for IRC sessions, which have no voice.
    conn: Option<Link>,
}

#[derive(Default)]
pub struct Hub {
    // A std mutex: every critical section is short and never awaits.
    sessions: Mutex<HashMap<SessionId, Session>>,
    next_session: AtomicU32,
}

/// The server has `max_clients` connections already.
#[derive(Debug)]
pub struct Full;

/// How to reach one session, to kick it. IRC sessions have no QUIC connection; they close
/// themselves when they get [`ServerMsg::Kicked`].
pub struct Handle {
    pub session: SessionId,
    pub tx: UnboundedSender<ServerMsg>,
    pub conn: Option<Link>,
}

/// What [`Hub::join_voice`] changed.
#[derive(Default)]
pub struct VoiceJoin {
    /// The joining session's new info, if it wasn't in that channel already.
    pub joined: Option<UserInfo>,
    /// Other sessions of the same identity taken out of voice, with their queues so they can be
    /// told why.
    pub moved: Vec<(UserInfo, UnboundedSender<ServerMsg>)>,
}

impl Hub {
    pub fn next_session_id(&self) -> SessionId {
        self.next_session.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Adds a session and returns everyone connected (including the new one), sorted by session.
    ///
    /// Each connection is a session of its own, so an identity can be here from several devices
    /// at once. The new session takes the identity's server mute and deafen from its other
    /// sessions, so connecting again doesn't lift them.
    pub fn register(
        &self,
        info: UserInfo,
        tx: UnboundedSender<ServerMsg>,
        conn: Option<Link>,
        max_clients: usize,
    ) -> Result<Vec<UserInfo>, Full> {
        self.register_with(info, tx, conn, max_clients, |_| None)
    }

    /// [`Hub::register`], queueing `first(users)` (the welcome) on the new session and announcing
    /// it to everyone else under the same lock, so the welcome is its first message and nobody
    /// hears about the session before it's announced.
    pub fn register_with(
        &self,
        mut info: UserInfo,
        tx: UnboundedSender<ServerMsg>,
        conn: Option<Link>,
        max_clients: usize,
        first: impl FnOnce(&[UserInfo]) -> Option<ServerMsg>,
    ) -> Result<Vec<UserInfo>, Full> {
        let mut sessions = self.sessions.lock().unwrap();
        if sessions.len() >= max_clients {
            return Err(Full);
        }
        if let Some(other) = sessions.values().find(|s| s.info.uid == info.uid) {
            info.voice.server_mute = other.info.voice.server_mute;
            info.voice.server_deaf = other.info.voice.server_deaf;
        }
        send_all(&sessions, &ServerMsg::UserJoined(info.clone()), None);
        let session = info.session;
        sessions.insert(session, Session { info, tx, conn });
        let mut users: Vec<UserInfo> = sessions.values().map(|s| s.info.clone()).collect();
        users.sort_by_key(|u| u.session);
        if let Some(msg) = first(&users) {
            let _ = sessions[&session].tx.send(msg);
        }
        Ok(users)
    }

    /// How many sessions are connected.
    pub fn online(&self) -> usize {
        self.sessions.lock().unwrap().len()
    }

    pub fn remove(&self, session: SessionId) -> Option<UserInfo> {
        self.sessions.lock().unwrap().remove(&session).map(|s| s.info)
    }

    pub fn user(&self, session: SessionId) -> Option<UserInfo> {
        self.sessions.lock().unwrap().get(&session).map(|s| s.info.clone())
    }

    /// The connected session of identity `uid`, if any.
    pub fn user_by_uid(&self, uid: &str) -> Option<UserInfo> {
        self.sessions.lock().unwrap().values().find(|s| s.info.uid == uid).map(|s| s.info.clone())
    }

    /// Applies `change` to a session's info and, if anything changed, tells everyone. Returns the
    /// new info if anything changed.
    ///
    /// Changes are announced under the lock that made them, so everyone hears them in the order
    /// they happened, even when another device's session changes this one.
    pub fn update(&self, session: SessionId, change: impl FnOnce(&mut UserInfo)) -> Option<UserInfo> {
        let mut sessions = self.sessions.lock().unwrap();
        let s = sessions.get_mut(&session)?;
        let before = s.info.clone();
        change(&mut s.info);
        let info = (s.info != before).then(|| s.info.clone())?;
        send_all(&sessions, &ServerMsg::UserUpdated(info.clone()), None);
        Some(info)
    }

    /// Applies `change` to every session of `uid`, for what belongs to the identity rather than
    /// to one device, and tells everyone. Returns the new info of the sessions that changed,
    /// sorted by session.
    pub fn update_identity(&self, uid: &str, change: impl Fn(&mut UserInfo)) -> Vec<UserInfo> {
        let mut sessions = self.sessions.lock().unwrap();
        let mut changed: Vec<UserInfo> = sessions
            .values_mut()
            .filter(|s| s.info.uid == uid)
            .filter_map(|s| {
                let before = s.info.clone();
                change(&mut s.info);
                (s.info != before).then(|| s.info.clone())
            })
            .collect();
        changed.sort_by_key(|u| u.session);
        for info in &changed {
            send_all(&sessions, &ServerMsg::UserUpdated(info.clone()), None);
        }
        changed
    }

    /// Puts `session` in `channel`, first taking any other session of the same identity out of
    /// voice: an identity is in voice from one device at a time. Done and announced under one
    /// lock, so two devices joining at once can't both end up in voice, for the server or for
    /// anyone watching. A device taken out hears why first, then everyone hears it leave before
    /// this session joins.
    pub fn join_voice(&self, session: SessionId, channel: ChannelId) -> VoiceJoin {
        self.join_voice_if(session, channel, |_| true)
    }

    /// [`Hub::join_voice`] if `allowed` passes the session's info, checked under the same lock.
    pub fn join_voice_if(
        &self,
        session: SessionId,
        channel: ChannelId,
        allowed: impl FnOnce(&UserInfo) -> bool,
    ) -> VoiceJoin {
        let mut sessions = self.sessions.lock().unwrap();
        let Some(uid) = sessions.get(&session).filter(|s| allowed(&s.info)).map(|s| s.info.uid.clone()) else {
            return VoiceJoin::default();
        };
        let mut moved: Vec<(UserInfo, UnboundedSender<ServerMsg>)> = sessions
            .iter_mut()
            .filter(|(id, s)| **id != session && s.info.uid == uid && s.info.voice_channel.is_some())
            .map(|(_, s)| {
                s.info.voice_channel = None;
                (s.info.clone(), s.tx.clone())
            })
            .collect();
        moved.sort_by_key(|(u, _)| u.session);
        let me = &mut sessions.get_mut(&session).expect("looked up above").info;
        let joined = (me.voice_channel != Some(channel)).then(|| {
            me.voice_channel = Some(channel);
            me.clone()
        });
        for (info, tx) in &moved {
            let _ = tx.send(ServerMsg::VoiceMovedElsewhere { session });
            send_all(&sessions, &ServerMsg::UserUpdated(info.clone()), None);
        }
        if let Some(info) = &joined {
            send_all(&sessions, &ServerMsg::UserUpdated(info.clone()), None);
        }
        VoiceJoin { joined, moved }
    }

    /// Everyone connected.
    pub fn users(&self) -> Vec<UserInfo> {
        self.sessions.lock().unwrap().values().map(|s| s.info.clone()).collect()
    }

    /// Takes everyone out of `channel` (it was deleted) and tells everyone. Returns their new
    /// info.
    pub fn evict_channel(&self, channel: ChannelId) -> Vec<UserInfo> {
        let mut sessions = self.sessions.lock().unwrap();
        let evicted: Vec<UserInfo> = sessions
            .values_mut()
            .filter(|s| s.info.voice_channel == Some(channel))
            .map(|s| {
                s.info.voice_channel = None;
                s.info.clone()
            })
            .collect();
        for info in &evicted {
            send_all(&sessions, &ServerMsg::UserUpdated(info.clone()), None);
        }
        evicted
    }

    /// True if the session came in over IRC.
    pub fn is_irc(&self, session: SessionId) -> bool {
        self.sessions.lock().unwrap().get(&session).is_some_and(|s| s.conn.is_none())
    }

    /// Takes everyone out of voice who fails `keep` (say, they lost `CONNECT_VOICE`) and tells
    /// everyone. Returns their new info.
    pub fn evict_voice_unless(&self, keep: impl Fn(&UserInfo) -> bool) -> Vec<UserInfo> {
        let mut sessions = self.sessions.lock().unwrap();
        let evicted: Vec<UserInfo> = sessions
            .values_mut()
            .filter(|s| s.info.voice_channel.is_some() && !keep(&s.info))
            .map(|s| {
                s.info.voice_channel = None;
                s.info.clone()
            })
            .collect();
        for info in &evicted {
            send_all(&sessions, &ServerMsg::UserUpdated(info.clone()), None);
        }
        evicted
    }

    /// Takes a deleted role from everyone connected. Clients drop it themselves on
    /// [`ServerMsg::RolesUpdated`], so nobody is told.
    pub fn strip_role(&self, role: RoleId) {
        for s in self.sessions.lock().unwrap().values_mut() {
            s.info.roles.retain(|r| *r != role);
        }
    }

    /// How to reach a session, and its info.
    pub fn handle(&self, session: SessionId) -> Option<(UnboundedSender<ServerMsg>, Option<Link>, UserInfo)> {
        let sessions = self.sessions.lock().unwrap();
        sessions.get(&session).map(|s| (s.tx.clone(), s.conn.clone(), s.info.clone()))
    }

    /// Every session of `uid`, sorted by session (for kicking and banning a person).
    pub fn sessions_of(&self, uid: &str) -> Vec<Handle> {
        let sessions = self.sessions.lock().unwrap();
        let mut found: Vec<Handle> = sessions
            .values()
            .filter(|s| s.info.uid == uid)
            .map(|s| Handle { session: s.info.session, tx: s.tx.clone(), conn: s.conn.clone() })
            .collect();
        found.sort_by_key(|h| h.session);
        found
    }

    /// Outbound queues of every session signed in as `uid` (for direct messages).
    pub fn senders_for_uid(&self, uid: &str) -> Vec<UnboundedSender<ServerMsg>> {
        let sessions = self.sessions.lock().unwrap();
        sessions.values().filter(|s| s.info.uid == uid).map(|s| s.tx.clone()).collect()
    }

    /// Sends a message to every session except `except`.
    pub fn broadcast(&self, msg: &ServerMsg, except: Option<SessionId>) {
        send_all(&self.sessions.lock().unwrap(), msg, except);
    }

    /// Connections that should hear `session`: everyone else in its voice channel who isn't
    /// deafened. Empty when the sender is muted (by themselves or an admin) or lacks `SPEAK`
    /// under `roles`, so a muted client can't talk by sending packets anyway.
    pub fn voice_peers(&self, session: SessionId, roles: &[Role]) -> Vec<Link> {
        let sessions = self.sessions.lock().unwrap();
        let Some(sender) = sessions.get(&session) else { return Vec::new() };
        let Some(channel) = sender.info.voice_channel else { return Vec::new() };
        if sender.info.voice.silenced() || !sender.info.permissions(roles).has(Permissions::SPEAK) {
            return Vec::new();
        }
        sessions
            .iter()
            .filter(|(id, s)| **id != session && s.info.voice_channel == Some(channel) && !s.info.voice.deafened())
            .filter_map(|(_, s)| s.conn.clone())
            .collect()
    }
}

/// Sends `msg` to every session except `except`, with the sessions lock already held.
fn send_all(sessions: &HashMap<SessionId, Session>, msg: &ServerMsg, except: Option<SessionId>) {
    for (id, s) in sessions {
        if Some(*id) != except {
            let _ = s.tx.send(msg.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fireside_proto::{UserProfile, VoiceState};
    use tokio::sync::mpsc;

    fn info(hub: &Hub, uid: &str, nickname: &str) -> UserInfo {
        UserInfo {
            session: hub.next_session_id(),
            uid: uid.into(),
            nickname: nickname.into(),
            avatar: None,
            roles: Vec::new(),
            first_seen: 0,
            voice_channel: None,
            voice: VoiceState::default(),
            security_level: 8,
            profile: UserProfile::default(),
            public_key: [0; 32],
        }
    }

    /// Registers a session and returns it with its queue.
    fn join(hub: &Hub, uid: &str, nickname: &str) -> (SessionId, mpsc::UnboundedReceiver<ServerMsg>) {
        let me = info(hub, uid, nickname);
        let session = me.session;
        let (tx, rx) = mpsc::unbounded_channel();
        hub.register(me, tx, None, 100).expect("room");
        (session, rx)
    }

    #[test]
    fn an_identity_can_connect_from_several_devices() {
        let hub = Hub::default();
        let (phone, _a) = join(&hub, "ash", "Ash");
        let (pc, _b) = join(&hub, "ash", "Ash");
        let (misty, _c) = join(&hub, "misty", "Misty");
        assert_ne!(phone, pc);
        // Both stay: nobody is pushed out.
        assert!(hub.user(phone).is_some() && hub.user(pc).is_some() && hub.user(misty).is_some());
        assert_eq!(hub.senders_for_uid("ash").len(), 2);
        assert_eq!(hub.sessions_of("ash").iter().map(|h| h.session).collect::<Vec<_>>(), [phone, pc]);

        // Removing one device leaves the other.
        assert!(hub.remove(phone).is_some());
        assert!(hub.user(pc).is_some());
        assert_eq!(hub.sessions_of("ash").len(), 1);
        assert!(hub.remove(phone).is_none());
    }

    #[test]
    fn max_clients_counts_connections() {
        let hub = Hub::default();
        let (tx, _rx) = mpsc::unbounded_channel();
        hub.register(info(&hub, "ash", "Ash"), tx.clone(), None, 2).unwrap();
        hub.register(info(&hub, "ash", "Ash"), tx.clone(), None, 2).unwrap();
        assert!(hub.register(info(&hub, "ash", "Ash"), tx, None, 2).is_err());
    }

    #[test]
    fn identity_changes_reach_every_session() {
        let hub = Hub::default();
        let (phone, _a) = join(&hub, "ash", "Ash");
        let (pc, _b) = join(&hub, "ash", "Ash");
        let (misty, _c) = join(&hub, "misty", "Misty");
        let changed = hub.update_identity("ash", |u| u.nickname = "Ash K".into());
        assert_eq!(changed.iter().map(|u| u.session).collect::<Vec<_>>(), [phone, pc]);
        assert!(changed.iter().all(|u| u.nickname == "Ash K"));
        assert_eq!(hub.user(misty).unwrap().nickname, "Misty");
        // Nothing to change: nothing to announce.
        assert!(hub.update_identity("ash", |u| u.nickname = "Ash K".into()).is_empty());
    }

    #[test]
    fn a_new_session_keeps_the_server_mute() {
        let hub = Hub::default();
        let (phone, _a) = join(&hub, "ash", "Ash");
        hub.update_identity("ash", |u| u.voice.server_mute = true);
        let (pc, _b) = join(&hub, "ash", "Ash");
        assert!(hub.user(pc).unwrap().voice.server_mute);
        assert!(hub.user(phone).unwrap().voice.server_mute);
        let (misty, _c) = join(&hub, "misty", "Misty");
        assert!(!hub.user(misty).unwrap().voice.server_mute);
    }

    #[test]
    fn joining_voice_takes_your_other_device_out() {
        let hub = Hub::default();
        let (phone, _a) = join(&hub, "ash", "Ash");
        let (pc, _b) = join(&hub, "ash", "Ash");
        let (misty, _c) = join(&hub, "misty", "Misty");

        let first = hub.join_voice(phone, 7);
        assert_eq!(first.joined.unwrap().voice_channel, Some(7));
        assert!(first.moved.is_empty());
        assert!(hub.join_voice(misty, 7).moved.is_empty());

        // The PC joins another channel: the phone leaves voice, Misty doesn't.
        let second = hub.join_voice(pc, 8);
        assert_eq!(second.joined.unwrap().voice_channel, Some(8));
        let moved: Vec<_> = second.moved.iter().map(|(u, _)| (u.session, u.voice_channel)).collect();
        assert_eq!(moved, [(phone, None)]);
        assert_eq!(hub.user(phone).unwrap().voice_channel, None);
        assert_eq!(hub.user(misty).unwrap().voice_channel, Some(7));

        // Joining where you already are changes nothing.
        let again = hub.join_voice(pc, 8);
        assert!(again.joined.is_none() && again.moved.is_empty());
        // Unknown sessions do nothing.
        assert!(hub.join_voice(999, 8).joined.is_none());
    }

    fn drain(rx: &mut mpsc::UnboundedReceiver<ServerMsg>) -> Vec<ServerMsg> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    /// The hub announces registrations and changes itself, under the lock that made them, so
    /// nothing goes out stale or out of order.
    #[test]
    fn the_hub_announces_changes_in_order() {
        let hub = Hub::default();
        let (misty, mut watcher) = join(&hub, "misty", "Misty");
        let (phone, mut phone_rx) = join(&hub, "ash", "Ash");
        assert!(matches!(&drain(&mut watcher)[..], [ServerMsg::UserJoined(u)] if u.session == phone));

        // The welcome is the new session's first message, before anything else queued for it.
        let pc_info = info(&hub, "ash", "Ash");
        let pc = pc_info.session;
        let (tx, mut pc_rx) = mpsc::unbounded_channel();
        hub.register_with(pc_info, tx, None, 100, |users| {
            Some(ServerMsg::Error { message: format!("welcome {}", users.len()) })
        })
        .unwrap();
        hub.update(misty, |u| u.nickname = "Misty W".into());
        let got = drain(&mut pc_rx);
        assert!(
            matches!(&got[..], [ServerMsg::Error { message }, ServerMsg::UserUpdated(_)] if message == "welcome 3")
        );

        // Voice hand-off: the phone hears why, then everyone sees it leave before the PC joins.
        hub.join_voice(phone, 7);
        drain(&mut watcher);
        drain(&mut phone_rx);
        hub.join_voice(pc, 7);
        assert!(matches!(
            &drain(&mut phone_rx)[..],
            [ServerMsg::VoiceMovedElsewhere { session }, ServerMsg::UserUpdated(a), ServerMsg::UserUpdated(b)]
                if *session == pc && a.session == phone && a.voice_channel.is_none()
                    && b.session == pc && b.voice_channel == Some(7)
        ));
        assert!(matches!(
            &drain(&mut watcher)[..],
            [ServerMsg::UserUpdated(a), ServerMsg::UserUpdated(b)] if a.session == phone && b.session == pc
        ));
    }
}
