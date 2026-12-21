//! Connects the audio engine to the server connections: which connection the microphone goes
//! to, whether transmitting and playback are allowed, which codec settings apply, and who each
//! voice sender is.
//!
//! Natively voice rides QUIC datagrams; in the browser, WebTransport's. Only [`Link`] differs.

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fireside_audio::{Audio, AudioEvent, AudioSettings, Cue, Source, TransmitMode};
use fireside_proto::{
    Channel, ChannelId, ClientMsg, ImageHash, Permissions, Role, RoleId, ServerMsg, SessionId, Sound, SoundId,
    UserInfo, VoiceSettings, VoiceState,
};

use crate::sounds::Sounds;
use crate::store::{self, ImageStore, LocalUser, VoiceMode};
use crate::{Event, ServerId, Sink};

/// The transport's share of [`VoiceStats`].
#[derive(Default)]
struct LinkStats {
    remote: Option<SocketAddr>,
    local_ip: Option<IpAddr>,
    rtt: Duration,
    min_rtt: Duration,
    udp_sent: Traffic,
    udp_received: Traffic,
    quic_sent: u64,
    quic_lost: u64,
    congestion_window: u64,
    mtu: u16,
}

/// Where voice datagrams go: a QUIC connection natively.
#[cfg(not(web))]
pub(crate) type Link = quinn::Connection;

#[cfg(not(web))]
fn link_id(link: &Link) -> usize {
    link.stable_id()
}

/// Fire and forget: a full send buffer just drops the frame.
#[cfg(not(web))]
fn send(link: &Link, datagram: Vec<u8>) -> bool {
    link.send_datagram(datagram.into()).is_ok()
}

#[cfg(not(web))]
fn link_stats(link: &Link) -> LinkStats {
    let quic = link.stats();
    LinkStats {
        remote: Some(link.remote_address()),
        local_ip: link.local_ip(),
        rtt: quic.path.rtt,
        min_rtt: quic.path.min_rtt,
        udp_sent: Traffic { packets: quic.udp_tx.datagrams, bytes: quic.udp_tx.bytes },
        udp_received: Traffic { packets: quic.udp_rx.datagrams, bytes: quic.udp_rx.bytes },
        quic_sent: quic.path.sent_packets,
        quic_lost: quic.path.lost_packets,
        congestion_window: quic.path.cwnd,
        mtu: quic.path.current_mtu,
    }
}

/// In the browser: the WebTransport session's datagram stream.
#[cfg(web)]
pub(crate) use crate::conn::web::VoiceLink as Link;

#[cfg(web)]
fn link_id(link: &Link) -> usize {
    link.id
}

#[cfg(web)]
fn send(link: &Link, datagram: Vec<u8>) -> bool {
    link.send(&datagram)
}

/// A browser doesn't give its connection's numbers synchronously, so only voice's own counters
/// show.
#[cfg(web)]
fn link_stats(_link: &Link) -> LinkStats {
    LinkStats::default()
}

/// Initial audio settings, usually from [`store::Settings`] (see [`AudioConfig::from_settings`]).
#[derive(Debug, Clone, PartialEq)]
pub struct AudioConfig {
    pub mode: VoiceMode,
    /// Voice activity threshold in dBFS.
    pub vad_threshold_db: f32,
    /// Device names from [`Event::AudioDevices`]; `None` is the system default.
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    /// Microphone and speaker volume, 0.0 to 2.0.
    pub input_volume: f32,
    pub output_volume: f32,
    /// Per-person mute and volume, by UID.
    pub local_users: BTreeMap<String, LocalUser>,
}

impl Default for AudioConfig {
    fn default() -> Self {
        let settings = store::Settings::default();
        Self {
            mode: settings.voice_mode,
            vad_threshold_db: settings.voice_activity_threshold,
            input_device: None,
            output_device: None,
            input_volume: 1.0,
            output_volume: 1.0,
            local_users: BTreeMap::new(),
        }
    }
}

impl AudioConfig {
    pub fn from_settings(settings: &store::Settings) -> Self {
        Self {
            mode: settings.voice_mode,
            vad_threshold_db: settings.voice_activity_threshold,
            input_device: settings.input_device.clone(),
            output_device: settings.output_device.clone(),
            input_volume: settings.input_volume,
            output_volume: settings.output_volume,
            local_users: settings.local_users.clone(),
        }
    }
}

pub(crate) fn transmit_mode(mode: VoiceMode) -> TransmitMode {
    match mode {
        VoiceMode::VoiceActivity => TransmitMode::VoiceActivity,
        VoiceMode::PushToTalk => TransmitMode::PushToTalk,
    }
}

pub(crate) fn local_user(user: LocalUser) -> fireside_audio::LocalUser {
    fireside_audio::LocalUser { muted: user.muted, volume: user.volume.clamp(0.0, 2.0) }
}

/// Packets and bytes in one direction.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Traffic {
    pub packets: u64,
    pub bytes: u64,
}

/// A snapshot of the voice connection, for the call stats panel. Counters run from when the
/// connection opened (voice ones from when the microphone started sending to it).
#[derive(Debug, Clone, PartialEq)]
pub struct VoiceStats {
    pub server: ServerId,
    /// The server's address. `None` in the browser, which doesn't say.
    pub remote: Option<SocketAddr>,
    pub local_ip: Option<IpAddr>,
    /// Smoothed round-trip time, and the lowest seen.
    pub rtt: Duration,
    pub min_rtt: Duration,
    /// Settings of the channel you're in.
    pub codec: VoiceSettings,
    /// The microphone may send (in voice, not muted or deafened).
    pub transmit: bool,
    /// Opus payloads sent and received.
    pub voice_sent: Traffic,
    pub voice_received: Traffic,
    /// Received voice frames missing from senders' sequence numbers.
    pub voice_lost: u64,
    /// Voice frames the connection refused to send.
    pub send_errors: u64,
    /// Everything on the wire, control traffic and encryption included.
    pub udp_sent: Traffic,
    pub udp_received: Traffic,
    /// QUIC packets sent and declared lost.
    pub quic_sent: u64,
    pub quic_lost: u64,
    pub congestion_window: u64,
    pub mtu: u16,
}

/// Outgoing voice counters, updated from the capture thread.
#[derive(Default)]
struct SentCounters {
    packets: AtomicU64,
    bytes: AtomicU64,
    errors: AtomicU64,
}

impl SentCounters {
    fn reset(&self) {
        for counter in [&self.packets, &self.bytes, &self.errors] {
            counter.store(0, Ordering::Relaxed);
        }
    }
}

/// Voice-relevant state of one live connection.
struct ConnVoice {
    conn: Link,
    session: SessionId,
    channel: Option<ChannelId>,
    /// When the user last joined a voice channel here; the newest one gets the microphone.
    joined: u64,
    state: VoiceState,
    /// Your roles, and every role on the server, for whether you may speak.
    my_roles: Vec<RoleId>,
    roles: Vec<Role>,
    /// The channels you can see.
    channels: HashMap<ChannelId, Channel>,
    received: Traffic,
    lost: u64,
    /// Last sequence number from each sender, for counting gaps.
    last_seq: HashMap<SessionId, u16>,
    /// Everyone else's voice channel, to chime when they come and go from yours.
    others: HashMap<SessionId, Option<ChannelId>>,
    /// The server's soundboard: each sound's clip.
    sounds: HashMap<SoundId, ImageHash>,
}

/// What to play for something that happened in voice.
enum Chime {
    Cue(Cue),
    /// Someone joining: their entry sound if they have one and this client has its clip, otherwise
    /// the cue.
    Entry {
        clip: Option<ImageHash>,
        from: Option<Source>,
        otherwise: Cue,
    },
    /// A soundboard sound someone played (`None`: you did).
    Sound {
        clip: ImageHash,
        from: Option<Source>,
    },
}

/// The audio engine plus everything needed to decide where voice goes.
pub(crate) struct Voice {
    pub audio: Audio,
    conns: Mutex<Conns>,
    /// Connection the microphone currently sends to. Read by the capture thread per packet.
    target: Arc<Mutex<Option<Link>>>,
    sent: Arc<SentCounters>,
    /// `(self_mute, self_deaf)` as of the last [`Self::route`].
    self_voice: Mutex<(bool, bool)>,
    sounds: Sounds,
}

#[derive(Default)]
struct Conns {
    by_server: HashMap<ServerId, ConnVoice>,
    joins: u64,
}

impl Voice {
    /// `sounds` caches soundboard clips.
    pub fn start(config: &AudioConfig, sink: Sink, sounds: ImageStore) -> Self {
        let target: Arc<Mutex<Option<Link>>> = Arc::default();
        let sent: Arc<SentCounters> = Arc::default();
        let settings = AudioSettings {
            mode: transmit_mode(config.mode),
            vad_threshold_db: config.vad_threshold_db,
            input_device: config.input_device.clone(),
            output_device: config.output_device.clone(),
            input_volume: config.input_volume,
            output_volume: config.output_volume,
        };
        let audio = Audio::start(
            settings,
            move |event| {
                sink(match event {
                    AudioEvent::LocalSpeaking(on) => Event::LocalSpeaking(on),
                    AudioEvent::InputLevel(db) => Event::InputLevel(db),
                    AudioEvent::Devices { inputs, outputs } => Event::AudioDevices { inputs, outputs },
                    AudioEvent::Error(e) => Event::AudioError(e),
                })
            },
            {
                let (target, sent) = (target.clone(), sent.clone());
                move |datagram: Vec<u8>| {
                    if let Some(conn) = target.lock().unwrap().as_ref() {
                        let len = datagram.len() as u64;
                        if send(conn, datagram) {
                            sent.packets.fetch_add(1, Ordering::Relaxed);
                            sent.bytes.fetch_add(len, Ordering::Relaxed);
                        } else {
                            sent.errors.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            },
        );
        for (uid, user) in &config.local_users {
            audio.set_local_user(uid.clone(), local_user(*user));
        }
        Self { audio, conns: Mutex::default(), target, sent, self_voice: Mutex::default(), sounds: Sounds::new(sounds) }
    }

    /// A connection was established.
    #[allow(clippy::too_many_arguments)]
    pub fn connected(
        &self,
        server: ServerId,
        conn: Link,
        session: SessionId,
        roles: &[Role],
        channels: &[Channel],
        users: &[UserInfo],
        sounds: &[Sound],
        self_voice: (bool, bool),
    ) {
        {
            let mut conns = self.conns.lock().unwrap();
            let me = users.iter().find(|u| u.session == session);
            let channel = me.and_then(|u| u.voice_channel);
            conns.joins += 1;
            let joined = conns.joins;
            conns.by_server.insert(
                server,
                ConnVoice {
                    conn,
                    session,
                    channel,
                    joined,
                    state: me.map(|u| u.voice).unwrap_or_default(),
                    my_roles: me.map(|u| u.roles.clone()).unwrap_or_default(),
                    roles: roles.to_vec(),
                    channels: by_id(channels),
                    received: Traffic::default(),
                    lost: 0,
                    last_seq: HashMap::new(),
                    others: users
                        .iter()
                        .filter(|u| u.session != session)
                        .map(|u| (u.session, u.voice_channel))
                        .collect(),
                    sounds: sound_clips(sounds),
                },
            );
        }
        for user in users.iter().filter(|u| u.session != session) {
            self.audio.set_source_uid(Source { server, session: user.session }, user.uid.clone());
        }
        self.route(self_voice);
    }

    /// Watches control messages for anything that affects voice.
    pub fn message(&self, server: ServerId, msg: &ServerMsg, self_voice: (bool, bool)) {
        let (changed, chime) = {
            let mut guard = self.conns.lock().unwrap();
            let conns = &mut *guard;
            let Some(c) = conns.by_server.get_mut(&server) else { return };
            // Other people's comings and goings only chime while you can hear the channel.
            let hearing = c.channel.is_some() && !self_voice.1 && !c.state.server_deaf;
            match msg {
                ServerMsg::UserJoined(user) | ServerMsg::UserUpdated(user) if user.session == c.session => {
                    if user.voice_channel.is_some() && user.voice_channel != c.channel {
                        conns.joins += 1;
                        c.joined = conns.joins;
                    }
                    let cue = match (c.channel, user.voice_channel) {
                        (before, Some(now)) if before != Some(now) => {
                            Some(Chime::Entry { clip: c.entry_clip(user), from: None, otherwise: Cue::Join })
                        }
                        (Some(_), None) => Some(Chime::Cue(Cue::Leave)),
                        _ => None,
                    };
                    let changed = (c.channel, c.state, &c.my_roles) != (user.voice_channel, user.voice, &user.roles);
                    c.channel = user.voice_channel;
                    c.state = user.voice;
                    c.my_roles.clone_from(&user.roles);
                    (changed, cue)
                }
                ServerMsg::UserJoined(user) | ServerMsg::UserUpdated(user) => {
                    self.audio.set_source_uid(Source { server, session: user.session }, user.uid.clone());
                    let before = c.others.insert(user.session, user.voice_channel).flatten();
                    let mine = c.channel;
                    let cue = if !hearing || before == user.voice_channel {
                        None
                    } else if user.voice_channel == mine {
                        let from = Some(Source { server, session: user.session });
                        Some(Chime::Entry { clip: c.entry_clip(user), from, otherwise: Cue::PeerJoin })
                    } else if before == mine {
                        Some(Chime::Cue(Cue::PeerLeave))
                    } else {
                        None
                    };
                    (false, cue)
                }
                ServerMsg::UserLeft { session } => {
                    self.audio.remove_source(Source { server, session: *session });
                    c.last_seq.remove(session);
                    let before = c.others.remove(session).flatten();
                    (false, (hearing && before.is_some() && before == c.channel).then_some(Chime::Cue(Cue::PeerLeave)))
                }
                ServerMsg::ChannelsUpdated(channels) => {
                    c.channels = by_id(channels);
                    (true, None)
                }
                ServerMsg::RolesUpdated(roles) => {
                    c.roles.clone_from(roles);
                    (true, None)
                }
                ServerMsg::ServerUpdated(info) => {
                    c.sounds = sound_clips(&info.sounds);
                    (false, None)
                }
                ServerMsg::SoundPlayed { session, sound } => {
                    let from = (*session != c.session).then_some(Source { server, session: *session });
                    let clip = c.sounds.get(sound).copied().filter(|_| hearing);
                    (false, clip.map(|clip| Chime::Sound { clip, from }))
                }
                _ => (false, None),
            }
        };
        // Before routing: a leave chime has to claim the speakers before playback stops.
        match chime {
            Some(Chime::Cue(cue)) => self.audio.play_cue(cue),
            Some(Chime::Entry { clip, from, otherwise }) => {
                let played =
                    clip.and_then(|clip| self.sounds.pcm(clip)).is_some_and(|pcm| self.audio.play_sound(&pcm, from));
                if !played {
                    self.audio.play_cue(otherwise);
                }
            }
            Some(Chime::Sound { clip, from }) => match self.sounds.pcm(clip) {
                Some(pcm) => {
                    self.audio.play_sound(&pcm, from);
                }
                None => self.sounds.wait(clip, from),
            },
            None => {}
        }
        if changed {
            self.route(self_voice);
        }
    }

    /// The messages that fetch the clips of these sounds that this client doesn't have yet.
    pub fn fetch_sounds(&self, sounds: &[Sound]) -> Vec<ClientMsg> {
        sounds.iter().filter_map(|s| self.sounds.want(s.clip)).collect()
    }

    /// A server answered [`ClientMsg::FetchSound`]: plays the sound if someone played it while
    /// it was on its way.
    pub fn sound_received(&self, clip: ImageHash, bytes: Option<&[u8]>) {
        for (pcm, from) in self.sounds.received(clip, bytes) {
            self.audio.play_sound(&pcm, from);
        }
    }

    /// Plays a soundboard clip to yourself only, if this client has it.
    pub fn preview_sound(&self, clip: ImageHash) {
        if let Some(pcm) = self.sounds.pcm(clip) {
            self.audio.play_sound(&pcm, None);
        }
    }

    /// A connection ended. `conn` is its link's id (QUIC's `stable_id` natively), so an old
    /// connection winding down after a reconnect doesn't unregister its replacement.
    pub fn disconnected(&self, server: ServerId, conn: usize, self_voice: (bool, bool)) {
        {
            let mut conns = self.conns.lock().unwrap();
            if conns.by_server.get(&server).is_none_or(|c| link_id(&c.conn) != conn) {
                return;
            }
            if conns.by_server.remove(&server).is_some_and(|c| c.channel.is_some()) {
                self.audio.play_cue(Cue::Leave);
            }
        }
        self.audio.remove_server(server);
        self.route(self_voice);
    }

    /// Received voice from a server.
    pub fn received(&self, server: ServerId, session: SessionId, seq: u16, opus: &[u8]) {
        if let Some(c) = self.conns.lock().unwrap().by_server.get_mut(&server) {
            c.received.packets += 1;
            c.received.bytes += opus.len() as u64;
            if let Some(last) = c.last_seq.insert(session, seq) {
                let ahead = seq.wrapping_sub(last);
                if (2..MAX_GAP).contains(&ahead) {
                    c.lost += u64::from(ahead - 1);
                } else if ahead > u16::MAX - MAX_GAP {
                    // A late frame, already counted as lost; keep the newest as the reference.
                    c.lost = c.lost.saturating_sub(1);
                    c.last_seq.insert(session, last);
                }
            }
        }
        self.audio.push(Source { server, session }, seq, opus);
    }

    /// The connection voice goes to, if you're in a voice channel.
    pub fn stats(&self) -> Option<VoiceStats> {
        let conns = self.conns.lock().unwrap();
        let (&server, c) = conns.by_server.iter().filter(|(_, c)| c.channel.is_some()).max_by_key(|(_, c)| c.joined)?;
        let link = link_stats(&c.conn);
        let state = c.state;
        let (self_mute, self_deaf) = *self.self_voice.lock().unwrap();
        Some(VoiceStats {
            server,
            remote: link.remote,
            local_ip: link.local_ip,
            rtt: link.rtt,
            min_rtt: link.min_rtt,
            codec: c.settings().clamped(),
            transmit: !(self_mute || self_deaf || state.server_mute || state.server_deaf) && c.may_speak(),
            voice_sent: Traffic {
                packets: self.sent.packets.load(Ordering::Relaxed),
                bytes: self.sent.bytes.load(Ordering::Relaxed),
            },
            voice_received: c.received,
            voice_lost: c.lost,
            send_errors: self.sent.errors.load(Ordering::Relaxed),
            udp_sent: link.udp_sent,
            udp_received: link.udp_received,
            quic_sent: link.quic_sent,
            quic_lost: link.quic_lost,
            congestion_window: link.congestion_window,
            mtu: link.mtu,
        })
    }

    /// Re-decides where the microphone goes and what's allowed. `self_voice` is the local
    /// `(self_mute, self_deaf)`.
    pub fn route(&self, (self_mute, self_deaf): (bool, bool)) {
        let conns = self.conns.lock().unwrap();
        let target = conns.by_server.values().filter(|c| c.channel.is_some()).max_by_key(|c| c.joined);
        let in_voice = target.is_some();
        let server_deaf = target.is_some_and(|c| c.state.server_deaf);
        let server_mute = target.is_some_and(|c| c.state.server_mute);
        // Nobody would hear it: the server drops voice from anyone muted or without `SPEAK`.
        let may_speak = target.is_some_and(ConnVoice::may_speak);
        let transmit = in_voice && may_speak && !self_mute && !self_deaf && !server_mute && !server_deaf;
        let playback = in_voice && !self_deaf && !server_deaf;
        if let Some(c) = target {
            self.audio.set_codec(c.settings());
        }
        *self.self_voice.lock().unwrap() = (self_mute, self_deaf);
        let mut current = self.target.lock().unwrap();
        let new = target.map(|c| c.conn.clone());
        if current.as_ref().map(link_id) != new.as_ref().map(link_id) {
            self.sent.reset();
        }
        *current = new;
        drop(current);
        drop(conns);
        self.audio.set_transmit(transmit);
        self.audio.set_playback(playback);
    }
}

/// A jump in a sender's sequence numbers bigger than this is a restart, not loss.
const MAX_GAP: u16 = 100;

/// How often [`crate::Event::VoiceStats`] reports while watched.
pub(crate) const STATS_EVERY: Duration = Duration::from_secs(1);

impl ConnVoice {
    /// Codec settings of your voice channel.
    fn settings(&self) -> VoiceSettings {
        self.channel.and_then(|id| self.channels.get(&id)).map(|c| c.voice).unwrap_or_default()
    }

    /// Whether you have `SPEAK` in your voice channel.
    fn may_speak(&self) -> bool {
        let channel = self.channel.and_then(|id| self.channels.get(&id));
        may_speak(&self.roles, &self.my_roles, channel)
    }
}

/// Whether someone with `my_roles` may speak in `channel`. A channel missing from your list (it
/// was just hidden from you, and you're about to be taken out) counts as no.
fn may_speak(roles: &[Role], my_roles: &[RoleId], channel: Option<&Channel>) -> bool {
    channel.is_some_and(|c| c.permissions(roles, my_roles).has(Permissions::SPEAK))
}

fn by_id(channels: &[Channel]) -> HashMap<ChannelId, Channel> {
    channels.iter().map(|c| (c.id, c.clone())).collect()
}

#[cfg(test)]
mod tests {
    use fireside_proto::{ChannelKind, EVERYONE_ROLE, Overwrite, Role};

    use super::*;

    fn role(id: RoleId, permissions: Permissions) -> Role {
        let (name, position) = (format!("role {id}"), i32::from(id != EVERYONE_ROLE));
        Role { id, name, color: None, permissions, position, hoist: false, mentionable: false }
    }

    #[test]
    fn no_speak_in_the_channel_means_no_microphone() {
        let roles = [role(EVERYONE_ROLE, Permissions::DEFAULT_EVERYONE), role(5, Permissions::NONE)];
        let mut channel = Channel {
            id: 1,
            name: "Lounge".into(),
            kind: ChannelKind::Voice,
            position: 0,
            voice: VoiceSettings::default(),
            topic: String::new(),
            category: None,
            slow_mode_secs: 0,
            overwrites: Vec::new(),
        };
        assert!(may_speak(&roles, &[], Some(&channel)));
        channel.overwrites =
            vec![Overwrite { role: EVERYONE_ROLE, allow: Permissions::NONE, deny: Permissions::SPEAK }];
        assert!(!may_speak(&roles, &[], Some(&channel)));
        channel.overwrites.push(Overwrite { role: 5, allow: Permissions::SPEAK, deny: Permissions::NONE });
        assert!(may_speak(&roles, &[5], Some(&channel)));
        // A channel that's gone from your list: no.
        assert!(!may_speak(&roles, &[5], None));
    }
}

fn sound_clips(sounds: &[Sound]) -> HashMap<SoundId, ImageHash> {
    sounds.iter().map(|s| (s.id, s.clip)).collect()
}

impl ConnVoice {
    /// The clip of `user`'s entry sound, if they have one and the server still lists it.
    fn entry_clip(&self, user: &UserInfo) -> Option<ImageHash> {
        user.entry_sound.and_then(|id| self.sounds.get(&id)).copied()
    }
}
