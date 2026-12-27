//! Live state: who's connected, where they are, and how to reach them.
//!
//! One identity may be connected several times at once (phone, PC, an IRC client), each its own
//! session. What belongs to the identity (nickname, avatar, profile, groups, server mute and
//! deafen, presence) is kept the same on all of its sessions; voice is per session, and only one
//! session per identity is in voice at a time.
//!
//! Not everyone sees every session: an identity that picked [`Presence::Invisible`] is left out
//! of everyone else's view unless it's in a voice channel they can see, and a voice channel
//! someone can't see is left out of what they're told about the people in it (see [`view`]).
//! The hub announces changes as each session sees them, so going invisible reads as leaving and
//! coming back as joining.

use std::collections::{HashMap, HashSet};
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use fireside_proto::{
    Channel, ChannelId, Permissions, Presence, Role, RoleId, ServerMsg, SessionId, SoundId, UserInfo,
};

use crate::link::Link;
use crate::outbox::Sender;

struct Session {
    info: UserInfo,
    /// Outbound control messages; a writer task drains it into the control stream.
    tx: Sender,
    /// For voice datagrams and closing. `None` for IRC sessions, which have no voice.
    conn: Option<Link>,
    /// This device says it's idle. `info.idle` is whether every device of the identity is.
    idle: bool,
}

/// Every channel with its overrides, and every role: who may see which voice channel.
pub struct Access {
    pub channels: Arc<Vec<Channel>>,
    pub roles: Arc<Vec<Role>>,
}

impl Access {
    fn sees(&self, member_roles: &[RoleId], channel: ChannelId) -> bool {
        let Some(c) = self.channels.iter().find(|c| c.id == channel) else { return false };
        c.permissions(&self.roles, member_roles).has(Permissions::VIEW_CHANNELS)
    }
}

/// The sessions, and the [`Access`] they're seen by (`None` until the server sets one, when
/// every voice channel shows).
#[derive(Default)]
struct Sessions {
    map: HashMap<SessionId, Session>,
    access: Option<Arc<Access>>,
    /// Identities under a server mute or deafen, as `(mute, deaf)` by UID, whether or not they're
    /// connected: every session of theirs is registered with it. See [`Hub::set_server_voice`].
    silenced: HashMap<String, (bool, bool)>,
    /// Identities that are timed out, connected or not: every session of theirs is server muted,
    /// whatever `silenced` says. See [`Hub::set_timed_out`].
    timed_out: HashSet<String>,
}

impl Sessions {
    /// Whether every session of `uid` is server muted and deafened.
    fn server_voice(&self, uid: &str) -> (bool, bool) {
        let (mute, deaf) = self.silenced.get(uid).copied().unwrap_or_default();
        (mute || self.timed_out.contains(uid), deaf)
    }
}

impl Deref for Sessions {
    type Target = HashMap<SessionId, Session>;
    fn deref(&self) -> &Self::Target {
        &self.map
    }
}

impl DerefMut for Sessions {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.map
    }
}

/// Who's looking: an identity and its roles. [`Viewer::ANYONE`] is anyone at all.
#[derive(Clone, Copy)]
struct Viewer<'a> {
    uid: &'a str,
    roles: &'a [RoleId],
}

impl<'a> Viewer<'a> {
    const ANYONE: Viewer<'static> = Viewer { uid: "", roles: &[] };

    fn of(info: &'a UserInfo) -> Self {
        Viewer { uid: &info.uid, roles: &info.roles }
    }
}

#[derive(Default)]
pub struct Hub {
    // A std mutex: every critical section is short and never awaits.
    sessions: Mutex<Sessions>,
    next_session: AtomicU32,
}

/// The server has `max_clients` connections already.
#[derive(Debug)]
pub struct Full;

/// How to reach one session, to kick it. IRC sessions have no QUIC connection; they close
/// themselves when they get [`ServerMsg::Kicked`].
pub struct Handle {
    pub session: SessionId,
    pub tx: Sender,
    pub conn: Option<Link>,
}

/// What [`Hub::join_voice_if`] changed.
#[derive(Default)]
pub struct VoiceJoin {
    /// The joining session's new info, if it wasn't in that channel already.
    pub joined: Option<UserInfo>,
    /// Other sessions of the same identity, taken out of voice.
    pub moved: Vec<UserInfo>,
}

/// The session `info` as `viewer` sees it, or `None` if they can't: their own identity's always
/// as it is; anyone else's without a voice channel the viewer can't see, and then only if it isn't
/// invisible or is (still) in voice.
fn view(info: &UserInfo, viewer: Viewer, access: Option<&Access>) -> Option<UserInfo> {
    if info.uid == viewer.uid {
        return Some(info.clone());
    }
    let mut seen = info.clone();
    if let (Some(channel), Some(access)) = (info.voice_channel, access)
        && !access.sees(viewer.roles, channel)
    {
        seen.voice_channel = None;
    }
    (seen.presence != Presence::Invisible || seen.voice_channel.is_some()).then_some(seen)
}

/// What `viewer` should be told when its view of a session goes from `was` to `now`.
fn change_message(was: Option<UserInfo>, now: Option<UserInfo>) -> Option<ServerMsg> {
    match (was, now) {
        (None, Some(now)) => Some(ServerMsg::UserJoined(now)),
        (Some(was), None) => Some(ServerMsg::UserLeft { session: was.session }),
        (Some(was), Some(now)) if was != now => Some(ServerMsg::UserUpdated(now)),
        _ => None,
    }
}

impl Hub {
    pub fn next_session_id(&self) -> SessionId {
        self.next_session.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Adds a session and returns everyone connected that it can see (itself included), sorted
    /// by session.
    ///
    /// Each connection is a session of its own, so an identity can be here from several devices
    /// at once. The new session comes in with the identity's server mute and deafen (see
    /// [`Hub::set_server_voice`]), whatever `info` says and whether or not another device is
    /// connected, so connecting again doesn't lift them. It takes the identity's presence from
    /// its other sessions, and starts out active.
    pub fn register(
        &self,
        info: UserInfo,
        tx: Sender,
        conn: Option<Link>,
        max_clients: usize,
    ) -> Result<Vec<UserInfo>, Full> {
        self.register_with(info, tx, conn, max_clients, |_| Vec::new())
    }

    /// [`Hub::register`], queueing `first(users)` (the welcome, and who didn't fit in it) on the new
    /// session and announcing it to everyone else under the same lock, so the welcome is its first
    /// message and nobody hears about the session before it's announced.
    pub fn register_with(
        &self,
        mut info: UserInfo,
        tx: Sender,
        conn: Option<Link>,
        max_clients: usize,
        first: impl FnOnce(&[UserInfo]) -> Vec<ServerMsg>,
    ) -> Result<Vec<UserInfo>, Full> {
        let mut sessions = self.sessions.lock().unwrap();
        if sessions.len() >= max_clients {
            return Err(Full);
        }
        (info.voice.server_mute, info.voice.server_deaf) = sessions.server_voice(&info.uid);
        if sessions.timed_out.contains(&info.uid) {
            info.entry_sound = None;
        }
        if let Some(other) = sessions.values().find(|s| s.info.uid == info.uid) {
            // Another device may have changed it since the caller read it from the database.
            info.presence = other.info.presence;
        }
        info.idle = false;
        announce(&sessions, None, Some(&info));
        let (session, uid) = (info.session, info.uid.clone());
        sessions.insert(session, Session { info, tx, conn, idle: false });
        let users = visible(&sessions, &uid);
        for msg in first(&users) {
            // However many there are: it's the server that's big, not the client that isn't reading.
            let _ = sessions[&session].tx.send_owed(msg);
        }
        // The identity's other devices may all have been idle; this one isn't.
        modify(&mut sessions, &uid, |_| {});
        Ok(users)
    }

    /// How many sessions are connected, as anyone can see: invisible ones aren't counted.
    pub fn online(&self) -> usize {
        let sessions = self.sessions.lock().unwrap();
        sessions.values().filter(|s| view(&s.info, Viewer::ANYONE, sessions.access.as_deref()).is_some()).count()
    }

    /// Takes a session out and tells everyone who could see it that it left. Returns its info if
    /// it was here.
    pub fn remove(&self, session: SessionId) -> Option<UserInfo> {
        let mut sessions = self.sessions.lock().unwrap();
        let gone = sessions.remove(&session)?.info;
        announce(&sessions, Some(&gone), None);
        // The devices left may all be idle.
        modify(&mut sessions, &gone.uid, |_| {});
        Some(gone)
    }

    pub fn user(&self, session: SessionId) -> Option<UserInfo> {
        self.sessions.lock().unwrap().get(&session).map(|s| s.info.clone())
    }

    /// The connected session of identity `uid`, if any.
    pub fn user_by_uid(&self, uid: &str) -> Option<UserInfo> {
        self.sessions.lock().unwrap().values().find(|s| s.info.uid == uid).map(|s| s.info.clone())
    }

    /// True if `uid` is connected and everyone can see it (it isn't invisible, or it's in a voice
    /// channel that everyone connected, and anyone with no roles, can see).
    pub fn seen_online(&self, uid: &str) -> bool {
        let sessions = self.sessions.lock().unwrap();
        let access = sessions.access.as_deref();
        let everyone_sees = |info: &UserInfo| {
            view(info, Viewer::ANYONE, access).is_some()
                && sessions.values().all(|v| view(info, Viewer::of(&v.info), access).is_some())
        };
        sessions.values().any(|s| s.info.uid == uid && everyone_sees(&s.info))
    }

    /// Replaces who may see which voice channel (after a channel, override or role changed) with
    /// `access()`, read under the lock so the last call always leaves the newest, and tells
    /// everyone whatever that changes about the people they see.
    pub fn set_access(&self, access: impl FnOnce() -> Access) {
        let mut sessions = self.sessions.lock().unwrap();
        let old = sessions.access.replace(Arc::new(access()));
        let new = sessions.access.clone();
        // Only where someone is in voice can it change.
        for viewer in sessions.values() {
            for subject in sessions.values().filter(|s| s.info.voice_channel.is_some()) {
                let was = view(&subject.info, Viewer::of(&viewer.info), old.as_deref());
                let now = view(&subject.info, Viewer::of(&viewer.info), new.as_deref());
                if let Some(msg) = change_message(was, now) {
                    let _ = viewer.tx.send(msg);
                }
            }
        }
    }

    /// Applies `change` to a session's info and, if anything changed, tells everyone who can see
    /// it. Returns the new info if anything changed.
    ///
    /// Changes are announced under the lock that made them, so everyone hears them in the order
    /// they happened, even when another device's session changes this one.
    pub fn update(&self, session: SessionId, change: impl FnOnce(&mut UserInfo)) -> Option<UserInfo> {
        let mut sessions = self.sessions.lock().unwrap();
        let uid = sessions.get(&session)?.info.uid.clone();
        let mut change = Some(change);
        let changed = modify(&mut sessions, &uid, |s| {
            if s.info.session == session
                && let Some(change) = change.take()
            {
                change(&mut s.info);
            }
        });
        changed.into_iter().find(|u| u.session == session)
    }

    /// Applies `change` to every session of `uid`, for what belongs to the identity rather than
    /// to one device, and tells everyone. Returns the new info of the sessions that changed,
    /// sorted by session.
    pub fn update_identity(&self, uid: &str, change: impl Fn(&mut UserInfo)) -> Vec<UserInfo> {
        modify(&mut self.sessions.lock().unwrap(), uid, |s| change(&mut s.info))
    }

    /// Server mutes and deafens identity `uid` (or lifts both): on every session it has now, and
    /// tells everyone, and on any it opens later, so disconnecting every device and coming back
    /// doesn't lift them. It needn't be connected. Remembered and applied under the lock sessions
    /// register under, so none can slip in between without it.
    ///
    /// Only in memory: the caller stores it first ([`crate::db::Db::set_server_voice`]), and the
    /// server hands back what's stored when it starts.
    pub fn set_server_voice(&self, uid: &str, mute: bool, deaf: bool) {
        let mut sessions = self.sessions.lock().unwrap();
        if mute || deaf {
            sessions.silenced.insert(uid.to_owned(), (mute, deaf));
        } else {
            sessions.silenced.remove(uid);
        }
        let voice = sessions.server_voice(uid);
        modify(&mut sessions, uid, |s| (s.info.voice.server_mute, s.info.voice.server_deaf) = voice);
    }

    /// Whether `uid` is under a server mute and deafen of their own, apart from any timeout.
    pub fn server_voice(&self, uid: &str) -> (bool, bool) {
        self.sessions.lock().unwrap().silenced.get(uid).copied().unwrap_or_default()
    }

    /// Mutes identity `uid` on every session it has or opens for as long as it's timed out, and
    /// tells everyone, older clients too, who know it as a server mute. The sound people hear when
    /// they join voice goes for that long, and is `entry_sound` again after.
    pub fn set_timed_out(&self, uid: &str, on: bool, entry_sound: Option<SoundId>) {
        let mut sessions = self.sessions.lock().unwrap();
        if on {
            sessions.timed_out.insert(uid.to_owned());
        } else {
            sessions.timed_out.remove(uid);
        }
        let (mute, _) = sessions.server_voice(uid);
        modify(&mut sessions, uid, |s| {
            s.info.voice.server_mute = mute;
            s.info.entry_sound = entry_sound.filter(|_| !on);
        });
    }

    /// Records whether this device is idle. When every device of the identity is, its sessions'
    /// [`UserInfo::idle`] is set (and cleared again when any one isn't), and everyone hears.
    pub fn set_idle(&self, session: SessionId, idle: bool) {
        let mut sessions = self.sessions.lock().unwrap();
        let Some(uid) = sessions.get(&session).map(|s| s.info.uid.clone()) else { return };
        modify(&mut sessions, &uid, |s| {
            if s.info.session == session {
                s.idle = idle;
            }
        });
    }

    /// Puts `session` in `channel` if `allowed` passes its info, first taking any other session of the same identity out of
    /// voice: an identity is in voice from one device at a time. Done and announced under one
    /// lock, so two devices joining at once can't both end up in voice, for the server or for
    /// anyone watching. A device taken out hears why first, then everyone hears it leave before
    /// this session joins.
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
        let mut moved: Vec<(UserInfo, UserInfo, Sender)> = sessions
            .iter_mut()
            .filter(|(id, s)| **id != session && s.info.uid == uid && s.info.voice_channel.is_some())
            .map(|(_, s)| {
                let before = s.info.clone();
                s.info.voice_channel = None;
                (before, s.info.clone(), s.tx.clone())
            })
            .collect();
        moved.sort_by_key(|(u, ..)| u.session);
        let me = &mut sessions.get_mut(&session).expect("looked up above").info;
        let joined = (me.voice_channel != Some(channel)).then(|| {
            let before = me.clone();
            me.voice_channel = Some(channel);
            (before, me.clone())
        });
        for (before, after, tx) in &moved {
            let _ = tx.send(ServerMsg::VoiceMovedElsewhere { session });
            announce(&sessions, Some(before), Some(after));
        }
        if let Some((before, after)) = &joined {
            announce(&sessions, Some(before), Some(after));
        }
        VoiceJoin {
            joined: joined.map(|(_, after)| after),
            moved: moved.into_iter().map(|(_, after, _)| after).collect(),
        }
    }

    /// Everyone connected, whoever can see them. For the server's own bookkeeping; anything
    /// shown to a member goes through [`Hub::users_visible_to`].
    pub fn users(&self) -> Vec<UserInfo> {
        self.sessions.lock().unwrap().values().map(|s| s.info.clone()).collect()
    }

    /// Everyone someone signed in as `viewer` can see, sorted by session.
    pub fn users_visible_to(&self, viewer: &str) -> Vec<UserInfo> {
        visible(&self.sessions.lock().unwrap(), viewer)
    }

    /// Takes everyone out of `channel` (it was deleted) and tells everyone. Returns their new
    /// info.
    pub fn evict_channel(&self, channel: ChannelId) -> Vec<UserInfo> {
        self.evict_voice_unless(|u| u.voice_channel != Some(channel))
    }

    /// True if the session came in over IRC.
    pub fn is_irc(&self, session: SessionId) -> bool {
        self.sessions.lock().unwrap().get(&session).is_some_and(|s| s.conn.is_none())
    }

    /// Takes everyone out of voice who fails `keep` (say, they lost `CONNECT_VOICE`) and tells
    /// everyone. Returns their new info.
    pub fn evict_voice_unless(&self, keep: impl Fn(&UserInfo) -> bool) -> Vec<UserInfo> {
        let mut sessions = self.sessions.lock().unwrap();
        let mut out: Vec<(String, SessionId)> = sessions
            .values()
            .filter(|s| s.info.voice_channel.is_some() && !keep(&s.info))
            .map(|s| (s.info.uid.clone(), s.info.session))
            .collect();
        out.sort();
        let mut evicted = Vec::new();
        for (uid, session) in out {
            let changed = modify(&mut sessions, &uid, |s| {
                if s.info.session == session {
                    s.info.voice_channel = None;
                }
            });
            evicted.extend(changed.into_iter().filter(|u| u.session == session));
        }
        evicted
    }

    /// Takes a deleted role from everyone connected. Clients drop it themselves on
    /// [`ServerMsg::RolesUpdated`], so nobody is told.
    pub fn strip_role(&self, role: RoleId) {
        let mut sessions = self.sessions.lock().unwrap();
        let mut changed = Vec::new();
        for s in sessions.values_mut().filter(|s| s.info.roles.contains(&role)) {
            let was = s.info.clone();
            s.info.roles.retain(|r| *r != role);
            changed.push(was);
        }
        // Not announced, but what they see may change.
        for was in changed {
            review(&sessions, &was);
        }
    }

    /// How to reach a session, and its info.
    pub fn handle(&self, session: SessionId) -> Option<(Sender, Option<Link>, UserInfo)> {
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
    pub fn senders_for_uid(&self, uid: &str) -> Vec<Sender> {
        let sessions = self.sessions.lock().unwrap();
        sessions.values().filter(|s| s.info.uid == uid).map(|s| s.tx.clone()).collect()
    }

    /// Sends a message to every session.
    pub fn broadcast(&self, msg: &ServerMsg) {
        self.broadcast_if(msg, |_| true);
    }

    /// Sends a message to everyone in a voice channel.
    pub fn send_to_voice_channel(&self, channel: ChannelId, msg: &ServerMsg) {
        let sessions = self.sessions.lock().unwrap();
        for s in sessions.values().filter(|s| s.info.voice_channel == Some(channel)) {
            let _ = s.tx.send(msg.clone());
        }
    }

    /// Sends a message about `session` (say, that it's typing) to every other session that can
    /// see it and whose info passes `keep` (checked under the lock).
    pub fn broadcast_about_if(&self, session: SessionId, msg: &ServerMsg, keep: impl Fn(&UserInfo) -> bool) {
        let sessions = self.sessions.lock().unwrap();
        let Some(subject) = sessions.get(&session) else { return };
        let access = sessions.access.as_deref();
        for (id, s) in sessions.iter() {
            if *id != session && view(&subject.info, Viewer::of(&s.info), access).is_some() && keep(&s.info) {
                let _ = s.tx.send(msg.clone());
            }
        }
    }

    /// Sends a message to every session whose info passes `keep`, checked under the lock (for what
    /// only some may see, like a channel's messages).
    pub fn broadcast_if(&self, msg: &ServerMsg, keep: impl Fn(&UserInfo) -> bool) {
        for s in self.sessions.lock().unwrap().values().filter(|s| keep(&s.info)) {
            let _ = s.tx.send(msg.clone());
        }
    }

    /// Sends every session (or just those of identity `only`) its own message, made from its
    /// info under the lock.
    pub fn send_each(&self, only: Option<&str>, make: impl Fn(&UserInfo) -> ServerMsg) {
        for s in self.sessions.lock().unwrap().values() {
            if only.is_none_or(|uid| s.info.uid == uid) {
                let _ = s.tx.send(make(&s.info));
            }
        }
    }

    /// Connections that should hear `session`: everyone else in its voice channel who isn't
    /// deafened. Empty when the sender is muted (by themselves or an admin) or `may_speak` says
    /// no (they lack `SPEAK` there), so a muted client can't talk by sending packets anyway.
    pub fn voice_peers(&self, session: SessionId, may_speak: impl FnOnce(&UserInfo) -> bool) -> Vec<Link> {
        let sessions = self.sessions.lock().unwrap();
        let Some(sender) = sessions.get(&session) else { return Vec::new() };
        let Some(channel) = sender.info.voice_channel else { return Vec::new() };
        if sender.info.voice.silenced() || !may_speak(&sender.info) {
            return Vec::new();
        }
        sessions
            .iter()
            .filter(|(id, s)| **id != session && s.info.voice_channel == Some(channel) && !s.info.voice.deafened())
            .filter_map(|(_, s)| s.conn.clone())
            .collect()
    }

    /// Where to send the sound of a stream `sharer` sends: to those of `listeners` that are still in
    /// its voice channel and aren't deafened, if `sharer` `may_speak` and no moderator has muted or deafened them. Muting
    /// themselves is about their microphone, so it doesn't matter here.
    pub fn stream_listeners(
        &self,
        sharer: SessionId,
        listeners: &std::collections::BTreeSet<SessionId>,
        may_speak: impl FnOnce(&UserInfo) -> bool,
    ) -> Vec<Link> {
        let sessions = self.sessions.lock().unwrap();
        hearing(&sessions, sharer, listeners, may_speak).into_iter().filter_map(|s| s.conn.clone()).collect()
    }

    /// [`Self::stream_listeners`], for sessions without a connection.
    #[cfg(test)]
    pub fn hears_stream(&self, sharer: SessionId, listeners: &std::collections::BTreeSet<SessionId>) -> Vec<SessionId> {
        let sessions = self.sessions.lock().unwrap();
        hearing(&sessions, sharer, listeners, |_| true).iter().map(|s| s.info.session).collect()
    }
}

/// The rules of [`Hub::stream_listeners`].
fn hearing<'a>(
    sessions: &'a Sessions,
    sharer: SessionId,
    listeners: &std::collections::BTreeSet<SessionId>,
    may_speak: impl FnOnce(&UserInfo) -> bool,
) -> Vec<&'a Session> {
    let Some(sender) = sessions.get(&sharer).map(|s| &s.info) else { return Vec::new() };
    if sender.voice.server_mute || sender.voice.server_deaf || !may_speak(sender) {
        return Vec::new();
    }
    let hears = |s: &&Session| {
        s.info.voice_channel.is_some() && s.info.voice_channel == sender.voice_channel && !s.info.voice.deafened()
    };
    listeners.iter().filter_map(|id| sessions.get(id)).filter(hears).collect()
}

/// Everyone someone signed in as `viewer` can see, as they see them, sorted by session.
fn visible(sessions: &Sessions, viewer: &str) -> Vec<UserInfo> {
    let roles = sessions.values().find(|s| s.info.uid == viewer).map_or(&[][..], |s| &s.info.roles);
    let viewer = Viewer { uid: viewer, roles };
    let mut users: Vec<UserInfo> =
        sessions.values().filter_map(|s| view(&s.info, viewer, sessions.access.as_deref())).collect();
    users.sort_by_key(|u| u.session);
    users
}

/// A session's roles changed from `was`'s: tells it whatever that changes about the people it
/// sees. Call with the sessions lock held.
fn review(sessions: &Sessions, was: &UserInfo) {
    let Some(me) = sessions.get(&was.session) else { return };
    let access = sessions.access.as_deref();
    for subject in sessions.values().filter(|s| s.info.voice_channel.is_some()) {
        let before = view(&subject.info, Viewer::of(was), access);
        let after = view(&subject.info, Viewer::of(&me.info), access);
        if let Some(msg) = change_message(before, after) {
            let _ = me.tx.send(msg);
        }
    }
}

/// Tells every session what changed about one session, as it sees it: [`ServerMsg::UserJoined`]
/// when it comes into view, [`ServerMsg::UserLeft`] when it goes out of view,
/// [`ServerMsg::UserUpdated`] when it stays in view and changed, and nothing otherwise. `None`
/// means not connected. Call with the sessions lock held.
fn announce(sessions: &Sessions, before: Option<&UserInfo>, after: Option<&UserInfo>) {
    let access = sessions.access.as_deref();
    for s in sessions.values() {
        let viewer = Viewer::of(&s.info);
        let was = before.and_then(|u| view(u, viewer, access));
        let now = after.and_then(|u| view(u, viewer, access));
        if let Some(msg) = change_message(was, now) {
            let _ = s.tx.send(msg);
        }
    }
}

/// Runs `change` on each session of `uid`, then brings their shared [`UserInfo::idle`] up to
/// date and announces whatever changed. Returns the sessions that changed, sorted by session.
fn modify(sessions: &mut Sessions, uid: &str, mut change: impl FnMut(&mut Session)) -> Vec<UserInfo> {
    let mut before: Vec<UserInfo> = sessions.values().filter(|s| s.info.uid == uid).map(|s| s.info.clone()).collect();
    before.sort_by_key(|u| u.session);
    for s in sessions.values_mut().filter(|s| s.info.uid == uid) {
        change(s);
    }
    let idle = sessions.values().filter(|s| s.info.uid == uid).all(|s| s.idle);
    for s in sessions.values_mut().filter(|s| s.info.uid == uid) {
        s.info.idle = idle;
    }
    let mut changed = Vec::new();
    for was in before {
        let now = &sessions[&was.session].info;
        if *now != was {
            announce(sessions, Some(&was), Some(now));
            if now.roles != was.roles {
                review(sessions, &was);
            }
            changed.push(now.clone());
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outbox::Receiver;
    use fireside_proto::{UserProfile, VoiceState};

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
            presence: Default::default(),
            idle: false,
            entry_sound: None,
        }
    }

    /// Registers a session and returns it with its queue.
    fn join(hub: &Hub, uid: &str, nickname: &str) -> (SessionId, Receiver) {
        let me = info(hub, uid, nickname);
        let session = me.session;
        let (tx, rx) = crate::outbox::channel();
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
        let (tx, _rx) = crate::outbox::channel();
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

    /// `(server mute, server deafen)` of a session.
    fn server_voice(hub: &Hub, session: SessionId) -> (bool, bool) {
        let voice = hub.user(session).unwrap().voice;
        (voice.server_mute, voice.server_deaf)
    }

    #[test]
    fn a_streams_sound_stops_with_a_moderators_mute_but_not_their_own() {
        let hub = Hub::default();
        let (ash, _a) = join(&hub, "ash", "Ash");
        let (misty, _b) = join(&hub, "misty", "Misty");
        let (brock, _c) = join(&hub, "brock", "Brock");
        let hears = |may_speak: bool| {
            let sessions = hub.sessions.lock().unwrap();
            let listeners = [misty, brock].into();
            hearing(&sessions, ash, &listeners, |_| may_speak).iter().map(|s| s.info.session).collect::<Vec<_>>()
        };
        let set = |session, voice| hub.sessions.lock().unwrap().get_mut(&session).unwrap().info.voice = voice;
        let place = |session, at| hub.sessions.lock().unwrap().get_mut(&session).unwrap().info.voice_channel = at;
        assert!(hears(true).is_empty(), "nobody is in a call");
        [ash, misty, brock].into_iter().for_each(|session| place(session, Some(3)));
        assert_eq!(hears(true), [misty, brock]);
        assert!(hears(false).is_empty());
        // Someone who has just left is still down as a listener for a moment.
        for elsewhere in [None, Some(4)] {
            place(brock, elsewhere);
            assert_eq!(hears(true), [misty]);
            place(brock, Some(3));
            place(ash, elsewhere);
            assert!(hears(true).is_empty());
            place(ash, Some(3));
        }
        set(ash, VoiceState { self_mute: true, self_deaf: true, ..Default::default() });
        assert_eq!(hears(true), [misty, brock]);
        for blocked in [
            VoiceState { server_mute: true, ..Default::default() },
            VoiceState { server_deaf: true, ..Default::default() },
        ] {
            set(ash, blocked);
            assert!(hears(true).is_empty());
        }
        set(ash, VoiceState::default());
        set(misty, VoiceState { self_deaf: true, ..Default::default() });
        assert_eq!(hears(true), [brock]);
    }

    #[test]
    fn a_server_mute_outlasts_every_session_leaving() {
        let hub = Hub::default();
        let (phone, _a) = join(&hub, "ash", "Ash");
        let (pc, _b) = join(&hub, "ash", "Ash");
        let (misty, mut misty_rx) = join(&hub, "misty", "Misty");
        drain(&mut misty_rx);

        // Both devices, and everyone hears of each.
        hub.set_server_voice("ash", true, false);
        assert_eq!((server_voice(&hub, phone), server_voice(&hub, pc)), ((true, false), (true, false)));
        let told = drain(&mut misty_rx);
        let muted = |session| ServerMsg::UserUpdated(hub.user(session).unwrap());
        assert_eq!(told, [muted(phone), muted(pc)]);

        // Nobody of theirs is left to copy it from; it's still there when they come back.
        hub.remove(phone);
        hub.remove(pc);
        let (pc, _b) = join(&hub, "ash", "Ash");
        assert_eq!(server_voice(&hub, pc), (true, false));
        // What the session says about itself doesn't come into it.
        hub.remove(pc);
        let mut wrong = info(&hub, "ash", "Ash");
        wrong.voice = VoiceState { server_deaf: true, ..Default::default() };
        let tablet = wrong.session;
        let (tx, _c) = crate::outbox::channel();
        hub.register(wrong, tx, None, 100).unwrap();
        assert_eq!(server_voice(&hub, tablet), (true, false));

        // Changed while they're away, they come back to the newest.
        hub.remove(tablet);
        hub.set_server_voice("ash", false, true);
        let (phone, _a) = join(&hub, "ash", "Ash");
        assert_eq!(server_voice(&hub, phone), (false, true));

        // Lifted, it's gone from the devices connected and from the next one.
        hub.set_server_voice("ash", false, false);
        assert_eq!(server_voice(&hub, phone), (false, false));
        hub.remove(phone);
        let (phone, _a) = join(&hub, "ash", "Ash");
        assert_eq!(server_voice(&hub, phone), (false, false));
        assert_eq!(server_voice(&hub, misty), (false, false));
    }

    #[test]
    fn joining_voice_takes_your_other_device_out() {
        let hub = Hub::default();
        let (phone, _a) = join(&hub, "ash", "Ash");
        let (pc, _b) = join(&hub, "ash", "Ash");
        let (misty, _c) = join(&hub, "misty", "Misty");

        let first = hub.join_voice_if(phone, 7, |_| true);
        assert_eq!(first.joined.unwrap().voice_channel, Some(7));
        assert!(first.moved.is_empty());
        assert!(hub.join_voice_if(misty, 7, |_| true).moved.is_empty());

        // The PC joins another channel: the phone leaves voice, Misty doesn't.
        let second = hub.join_voice_if(pc, 8, |_| true);
        assert_eq!(second.joined.unwrap().voice_channel, Some(8));
        let moved: Vec<_> = second.moved.iter().map(|u| (u.session, u.voice_channel)).collect();
        assert_eq!(moved, [(phone, None)]);
        assert_eq!(hub.user(phone).unwrap().voice_channel, None);
        assert_eq!(hub.user(misty).unwrap().voice_channel, Some(7));

        // Joining where you already are changes nothing.
        let again = hub.join_voice_if(pc, 8, |_| true);
        assert!(again.joined.is_none() && again.moved.is_empty());
        // Unknown sessions do nothing.
        assert!(hub.join_voice_if(999, 8, |_| true).joined.is_none());
    }

    fn drain(rx: &mut Receiver) -> Vec<ServerMsg> {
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
        let (tx, mut pc_rx) = crate::outbox::channel();
        hub.register_with(pc_info, tx, None, 100, |users| {
            vec![ServerMsg::Error { message: format!("welcome {}", users.len()) }]
        })
        .unwrap();
        hub.update(misty, |u| u.nickname = "Misty W".into());
        let got = drain(&mut pc_rx);
        assert!(
            matches!(&got[..], [ServerMsg::Error { message }, ServerMsg::UserUpdated(_)] if message == "welcome 3")
        );

        // Voice hand-off: the phone hears why, then everyone sees it leave before the PC joins.
        hub.join_voice_if(phone, 7, |_| true);
        drain(&mut watcher);
        drain(&mut phone_rx);
        hub.join_voice_if(pc, 7, |_| true);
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

    fn sessions_in(users: &[UserInfo]) -> Vec<SessionId> {
        users.iter().map(|u| u.session).collect()
    }

    /// Invisible reads as gone to everyone else, and as nothing at all to your own devices.
    #[test]
    fn invisible_people_look_offline_to_everyone_else() {
        let hub = Hub::default();
        let (misty, mut watcher) = join(&hub, "misty", "Misty");
        let (phone, _a) = join(&hub, "ash", "Ash");
        let (pc, mut pc_rx) = join(&hub, "ash", "Ash");
        drain(&mut watcher);
        drain(&mut pc_rx);

        hub.update_identity("ash", |u| u.presence = Presence::Invisible);
        assert!(matches!(
            &drain(&mut watcher)[..],
            [ServerMsg::UserLeft { session: a }, ServerMsg::UserLeft { session: b }] if *a == phone && *b == pc
        ));
        // Ash's own devices still see each other, with the new status.
        assert!(matches!(
            &drain(&mut pc_rx)[..],
            [ServerMsg::UserUpdated(a), ServerMsg::UserUpdated(b)]
                if a.session == phone && b.session == pc && b.presence == Presence::Invisible
        ));
        assert_eq!(sessions_in(&hub.users_visible_to("misty")), [misty]);
        assert_eq!(sessions_in(&hub.users_visible_to("ash")), [misty, phone, pc]);
        assert!(!hub.seen_online("ash"));
        assert_eq!(hub.online(), 1, "the public count leaves them out");

        // Changes nobody else can see go to nobody else, typing included.
        hub.update_identity("ash", |u| u.nickname = "Ash K".into());
        hub.broadcast_about_if(pc, &ServerMsg::Typing { channel: 1, session: pc }, |_| true);
        assert!(drain(&mut watcher).is_empty());
        assert_eq!(drain(&mut pc_rx).len(), 2, "both renames reach Ash's own device");

        // Someone joining now doesn't see them either.
        let brock = info(&hub, "brock", "Brock");
        let (tx, _rx) = crate::outbox::channel();
        let seen = hub.register(brock, tx, None, 100).unwrap();
        assert!(seen.iter().all(|u| u.uid != "ash"));
        drain(&mut watcher);

        // A new device of theirs stays invisible too.
        let (tablet, _t) = join(&hub, "ash", "Ash");
        assert_eq!(hub.user(tablet).unwrap().presence, Presence::Invisible);
        assert!(drain(&mut watcher).is_empty());

        // Coming back reads as joining.
        hub.update_identity("ash", |u| u.presence = Presence::Online);
        let back = drain(&mut watcher);
        assert_eq!(back.len(), 3);
        assert!(back.iter().all(|m| matches!(m, ServerMsg::UserJoined(u) if u.uid == "ash")));
        assert!(hub.seen_online("ash"));
    }

    /// People in a call can always see who's in it.
    #[test]
    fn invisible_people_show_while_in_voice() {
        let hub = Hub::default();
        let (_misty, mut watcher) = join(&hub, "misty", "Misty");
        let (phone, _a) = join(&hub, "ash", "Ash");
        let (pc, _b) = join(&hub, "ash", "Ash");
        hub.update_identity("ash", |u| u.presence = Presence::Invisible);
        drain(&mut watcher);

        hub.join_voice_if(pc, 7, |_| true);
        assert!(matches!(
            &drain(&mut watcher)[..],
            [ServerMsg::UserJoined(u)] if u.session == pc && u.voice_channel == Some(7)
        ));
        assert_eq!(sessions_in(&hub.users_visible_to("misty")).len(), 2);
        assert!(hub.seen_online("ash"));

        // Moving the call to the phone: the PC goes out of sight, the phone comes into it.
        hub.join_voice_if(phone, 7, |_| true);
        assert!(matches!(
            &drain(&mut watcher)[..],
            [ServerMsg::UserLeft { session: a }, ServerMsg::UserJoined(b)] if *a == pc && b.session == phone
        ));
        // Leaving voice: gone again.
        hub.update(phone, |u| u.voice_channel = None);
        assert!(matches!(&drain(&mut watcher)[..], [ServerMsg::UserLeft { session }] if *session == phone));
        // So is being evicted, for anyone still in a channel.
        hub.join_voice_if(pc, 8, |_| true);
        drain(&mut watcher);
        hub.evict_channel(8);
        assert!(matches!(&drain(&mut watcher)[..], [ServerMsg::UserLeft { session }] if *session == pc));
    }

    #[test]
    fn idle_needs_every_device() {
        let hub = Hub::default();
        let (_misty, mut watcher) = join(&hub, "misty", "Misty");
        let (phone, _a) = join(&hub, "ash", "Ash");
        let (pc, _b) = join(&hub, "ash", "Ash");
        drain(&mut watcher);
        let idle = |s| hub.user(s).unwrap().idle;

        hub.set_idle(phone, true);
        assert!(!idle(phone) && !idle(pc));
        assert!(drain(&mut watcher).is_empty(), "nothing anyone can see changed");

        hub.set_idle(pc, true);
        assert!(idle(phone) && idle(pc));
        assert_eq!(hub.user(pc).unwrap().shown_presence(), Presence::Away);
        assert_eq!(drain(&mut watcher).len(), 2);

        // A device that comes back, or a new one, makes the person active again.
        hub.set_idle(phone, false);
        assert!(!idle(pc));
        hub.set_idle(phone, true);
        assert!(idle(pc));
        let (tablet, _t) = join(&hub, "ash", "Ash");
        assert!(!idle(pc) && !idle(tablet));
        // And when the only active device leaves, the rest are idle.
        hub.remove(tablet);
        assert!(idle(phone) && idle(pc));
    }
}
