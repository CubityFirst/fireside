//! Connects the audio engine to the server connections: which connection the microphone goes
//! to, whether transmitting and playback are allowed, which codec settings apply, and who each
//! voice sender is.
//!
//! Natively voice rides QUIC datagrams; in the browser, WebTransport's. Only [`Link`] differs.

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use fireside_audio::{Audio, AudioEvent, AudioSettings, Cue, NoiseSuppression, Source, TransmitMode};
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
    pub echo_cancellation: bool,
    pub noise_suppression: NoiseSuppression,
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
            echo_cancellation: settings.echo_cancellation,
            noise_suppression: settings.noise_suppression_level(),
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
            echo_cancellation: settings.echo_cancellation,
            noise_suppression: settings.noise_suppression_level(),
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
    /// The microphone may send (in voice, not muted or deafened, and not being tested).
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
    sounds: Sounds,
    /// Things for tests to do at moments that are otherwise hard to hit.
    #[cfg(test)]
    meanwhile: Mutex<HashMap<&'static str, Act>>,
}

#[cfg(test)]
type Act = Box<dyn FnOnce() + Send>;

/// Everything routing goes by. Its lock is held until the audio engine has been told, so what's
/// decided last is also what applies last.
#[derive(Default)]
struct Conns {
    by_server: HashMap<ServerId, ConnVoice>,
    joins: u64,
    /// Your own `(self_mute, self_deaf)`. Only here, so nobody can route by an old copy.
    self_voice: (bool, bool),
}

impl Voice {
    /// `self_voice` is the initial `(self_mute, self_deaf)`. `sounds` caches soundboard clips.
    pub fn start(config: &AudioConfig, self_voice: (bool, bool), sink: Sink, sounds: ImageStore) -> Self {
        let target: Arc<Mutex<Option<Link>>> = Arc::default();
        let sent: Arc<SentCounters> = Arc::default();
        let settings = AudioSettings {
            mode: transmit_mode(config.mode),
            vad_threshold_db: config.vad_threshold_db,
            input_device: config.input_device.clone(),
            output_device: config.output_device.clone(),
            input_volume: config.input_volume,
            output_volume: config.output_volume,
            echo_cancellation: config.echo_cancellation,
            noise_suppression: config.noise_suppression,
        };
        let audio = Audio::start(
            settings,
            move |event| {
                sink(match event {
                    AudioEvent::LocalSpeaking(on) => Event::LocalSpeaking(on),
                    AudioEvent::InputLevel { db, raw_db } => Event::InputLevel { db, raw_db },
                    AudioEvent::Devices { inputs, outputs } => Event::AudioDevices { inputs, outputs },
                    AudioEvent::Error(e) => Event::AudioError(e),
                    AudioEvent::MicError(e) => Event::MicError(e),
                    AudioEvent::StrongSuppressionTooSlow => Event::StrongSuppressionTooSlow,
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
        Self {
            audio,
            conns: Mutex::new(Conns { self_voice, ..Conns::default() }),
            target,
            sent,
            sounds: Sounds::new(sounds),
            #[cfg(test)]
            meanwhile: Mutex::default(),
        }
    }

    /// Your own `(self_mute, self_deaf)`.
    pub fn self_voice(&self) -> (bool, bool) {
        self.conns.lock().unwrap().self_voice
    }

    /// Mutes or deafens you. Nothing is sent any more once this returns.
    pub fn set_self_voice(&self, self_mute: bool, self_deaf: bool) {
        let mut conns = self.conns.lock().unwrap();
        conns.self_voice = (self_mute, self_deaf);
        self.route(&conns);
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
        self.route(&self.conns.lock().unwrap());
    }

    /// Watches control messages for anything that affects voice.
    pub fn message(&self, server: ServerId, msg: &ServerMsg) {
        let (changed, chime) = {
            let mut guard = self.conns.lock().unwrap();
            let conns = &mut *guard;
            let Some(c) = conns.by_server.get_mut(&server) else { return };
            // Other people's comings and goings only chime while you can hear the channel.
            let hearing = c.channel.is_some() && !conns.self_voice.1 && !c.state.server_deaf;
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
        #[cfg(test)]
        self.meanwhile("before routing a message");
        if changed {
            self.route(&self.conns.lock().unwrap());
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
    pub fn disconnected(&self, server: ServerId, conn: usize) {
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
        self.route(&self.conns.lock().unwrap());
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
        Some(VoiceStats {
            server,
            remote: link.remote,
            local_ip: link.local_ip,
            rtt: link.rtt,
            min_rtt: link.min_rtt,
            codec: c.settings().clamped(),
            transmit: self.audio.may_send(),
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

    /// Re-decides where the microphone goes and what's allowed. Takes the locked state, so that
    /// it's current, and still is when the audio engine hears.
    fn route(&self, conns: &MutexGuard<'_, Conns>) {
        let (self_mute, self_deaf) = conns.self_voice;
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
        let mut current = self.target.lock().unwrap();
        let new = target.map(|c| c.conn.clone());
        if current.as_ref().map(link_id) != new.as_ref().map(link_id) {
            self.sent.reset();
        }
        *current = new;
        drop(current);
        #[cfg(test)]
        self.meanwhile("before telling the engine");
        self.audio.set_transmit(transmit);
        self.audio.set_playback(playback);
    }

    #[cfg(test)]
    fn meanwhile(&self, moment: &'static str) {
        let act = self.meanwhile.lock().unwrap().remove(moment);
        if let Some(act) = act {
            act();
        }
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

fn sound_clips(sounds: &[Sound]) -> HashMap<SoundId, ImageHash> {
    sounds.iter().map(|s| (s.id, s.clip)).collect()
}

impl ConnVoice {
    /// The clip of `user`'s entry sound, if they have one and the server still lists it.
    fn entry_clip(&self, user: &UserInfo) -> Option<ImageHash> {
        user.entry_sound.and_then(|id| self.sounds.get(&id)).copied()
    }
}

#[cfg(test)]
mod tests {
    use fireside_proto::{ChannelKind, EVERYONE_ROLE, Overwrite, Role};

    use super::*;

    fn role(id: RoleId, permissions: Permissions) -> Role {
        let (name, position) = (format!("role {id}"), i32::from(id != EVERYONE_ROLE));
        Role { id, name, color: None, permissions, position, hoist: false, mentionable: false }
    }

    fn lounge() -> Channel {
        Channel {
            id: 1,
            name: "Lounge".into(),
            kind: ChannelKind::Voice,
            position: 0,
            voice: VoiceSettings::default(),
            topic: String::new(),
            category: None,
            slow_mode_secs: 0,
            overwrites: Vec::new(),
        }
    }

    /// A connection to nobody in particular, on this machine.
    async fn link() -> (Link, [quinn::Endpoint; 2]) {
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let made = rcgen::generate_simple_self_signed(vec!["test".to_owned()]).unwrap();
        let key = rustls::pki_types::PrivateKeyDer::Pkcs8(made.signing_key.serialize_der().into());
        let mut tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![made.cert.der().clone()], key)
            .unwrap();
        tls.alpn_protocols = vec![fireside_proto::ALPN.to_vec()];
        let tls = quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap();
        let here = "127.0.0.1:0".parse().unwrap();
        let server = quinn::Endpoint::server(quinn::ServerConfig::with_crypto(Arc::new(tls)), here).unwrap();
        let client = quinn::Endpoint::client(here).unwrap();
        let (config, _) = crate::tls::client_config(None).unwrap();
        let connecting = client.connect_with(config, server.local_addr().unwrap(), "test").unwrap();
        let accepting = async { server.accept().await.unwrap().await.unwrap() };
        let (link, _) = tokio::join!(connecting, accepting);
        (link.unwrap(), [server, client])
    }

    /// Someone in a voice channel, free to speak. No device is opened: there are none by these
    /// names.
    async fn in_voice() -> (Arc<Voice>, UserInfo, [quinn::Endpoint; 2]) {
        let config = AudioConfig {
            input_device: Some("no such microphone".into()),
            output_device: Some("no such speakers".into()),
            ..AudioConfig::default()
        };
        let sounds = ImageStore::sounds(std::env::temp_dir().join("fireside-no-sounds"));
        let voice = Arc::new(Voice::start(&config, (false, false), Arc::new(|_| {}), sounds));
        let me = UserInfo {
            session: 7,
            uid: "me".into(),
            nickname: "me".into(),
            avatar: None,
            roles: Vec::new(),
            first_seen: 0,
            voice_channel: Some(1),
            voice: VoiceState::default(),
            security_level: 8,
            profile: Default::default(),
            public_key: [0; 32],
            presence: Default::default(),
            idle: false,
            entry_sound: None,
        };
        let (link, endpoints) = link().await;
        let roles = [role(EVERYONE_ROLE, Permissions::DEFAULT_EVERYONE)];
        voice.connected(1, link, 7, &roles, &[lounge()], std::slice::from_ref(&me), &[]);
        assert!(voice.audio.may_send());
        (voice, me, endpoints)
    }

    /// A message that changes nothing about whether you may speak, but has to be routed.
    fn about_me(me: &UserInfo) -> ServerMsg {
        ServerMsg::UserUpdated(UserInfo { roles: vec![5], ..me.clone() })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn muting_while_a_message_is_handled_sticks() {
        for test in [false, true] {
            let (voice, me, _endpoints) = in_voice().await;
            let muting = voice.clone();
            voice.meanwhile.lock().unwrap().insert(
                "before routing a message",
                Box::new(move || {
                    // As the app does it: a microphone test is a mute too.
                    muting.set_self_voice(true, false);
                    muting.audio.set_monitor(test);
                }),
            );
            voice.message(1, &about_me(&me));
            assert!(!voice.audio.may_send(), "test {test}");
            assert!(!voice.stats().unwrap().transmit);
            // The test ends, still muted, then not.
            voice.audio.set_monitor(false);
            assert!(!voice.audio.may_send());
            voice.set_self_voice(false, false);
            assert!(voice.audio.may_send());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn what_is_decided_last_applies_last() {
        let (voice, me, _endpoints) = in_voice().await;
        let (muting, (tx, rx)) = (voice.clone(), std::sync::mpsc::channel());
        voice.meanwhile.lock().unwrap().insert(
            "before telling the engine",
            Box::new(move || {
                let (done, muted) = std::sync::mpsc::channel();
                let thread = std::thread::spawn(move || {
                    muting.set_self_voice(true, false);
                    let _ = done.send(());
                });
                // Time to overtake, if it could.
                let _ = muted.recv_timeout(Duration::from_millis(200));
                tx.send(thread).unwrap();
            }),
        );
        voice.message(1, &about_me(&me));
        rx.recv().unwrap().join().unwrap();
        assert!(!voice.audio.may_send());
    }

    /// Whatever routing says, a test keeps the microphone to itself.
    #[tokio::test(flavor = "multi_thread")]
    async fn routing_during_a_test_sends_nothing() {
        let (voice, me, _endpoints) = in_voice().await;
        voice.audio.set_monitor(true);
        voice.message(1, &about_me(&me));
        assert!(!voice.audio.may_send());
        voice.set_self_voice(false, false);
        assert!(!voice.audio.may_send());
    }

    #[test]
    fn no_speak_in_the_channel_means_no_microphone() {
        let roles = [role(EVERYONE_ROLE, Permissions::DEFAULT_EVERYONE), role(5, Permissions::NONE)];
        let mut channel = lounge();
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
