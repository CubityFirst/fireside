//! Connects the audio engine to the server connections: which connection the microphone goes
//! to, whether transmitting and playback are allowed, whether anyone would hear it, which codec
//! settings apply, and who each voice sender is.
//!
//! Natively voice rides QUIC datagrams; in the browser, WebTransport's. Only [`Link`] differs.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
#[cfg(not(web))]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use fireside_audio::{Audio, AudioDevice, AudioEvent, AudioSettings, Cue, NoiseSuppression, Source, TransmitMode};
use fireside_proto::{
    Channel, ChannelId, ClientMsg, ImageHash, Permissions, Role, RoleId, ServerMsg, SessionId, Sound, SoundId,
    UserInfo, VoiceSettings, VoiceState,
};

use crate::rt::Instant;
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
pub(crate) use fireside_net::VoiceLink as Link;

#[cfg(not(web))]
pub(crate) fn link_id(link: &Link) -> usize {
    link.conn().stable_id()
}

/// Fire and forget: a frame that can't leave in time is dropped.
#[cfg(not(web))]
fn send(link: &Link, datagram: Vec<u8>) -> bool {
    link.send(datagram.into())
}

#[cfg(not(web))]
fn round_trip(link: &Link) -> Duration {
    link.conn().rtt()
}

#[cfg(not(web))]
fn link_stats(link: &Link) -> LinkStats {
    let conn = link.conn();
    let quic = conn.stats();
    LinkStats {
        remote: Some(conn.remote_address()),
        local_ip: conn.local_ip(),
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
pub(crate) fn link_id(link: &Link) -> usize {
    link.id
}

#[cfg(web)]
fn send(link: &Link, datagram: Vec<u8>) -> bool {
    link.send(&datagram)
}

/// A guess: see [`link_stats`].
#[cfg(web)]
fn round_trip(_link: &Link) -> Duration {
    Duration::from_millis(50)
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
    /// Devices from [`Event::AudioDevices`]; `None` is the system default.
    pub input_device: Option<AudioDevice>,
    pub output_device: Option<AudioDevice>,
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
            input_device: settings.device(true),
            output_device: settings.device(false),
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
    /// Someone in the channel can hear you. While nobody can, voice isn't sent.
    pub heard: bool,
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
    fn send(&self, link: &Link, datagram: Vec<u8>) {
        let len = datagram.len() as u64;
        if send(link, datagram) {
            self.packets.fetch_add(1, Ordering::Relaxed);
            self.bytes.fetch_add(len, Ordering::Relaxed);
        } else {
            self.errors.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn reset(&self) {
        for counter in [&self.packets, &self.bytes, &self.errors] {
            counter.store(0, Ordering::Relaxed);
        }
    }
}

/// Where the microphone's packets go.
#[derive(Default)]
struct Upload {
    link: Option<Link>,
    /// Someone would hear them. While nobody would, the server would only throw them away.
    heard: bool,
    /// The last [`HELD_FOR`] of packets that weren't sent because nobody would hear them.
    held: VecDeque<(Instant, Vec<u8>)>,
}

/// The longest a packet nobody heard is kept, and the most sound sent at once from those.
/// Receivers' jitter buffers cut the start off past 100 ms, and the next packet can come before
/// they play any.
const HELD_FOR: Duration = Duration::from_millis(80);

impl Upload {
    /// Takes the microphone's next packet. The ones that aren't sent use up their sequence numbers
    /// too, so to a new listener it's the same as if the server had dropped them.
    fn packet(&mut self, datagram: Vec<u8>, sent: &SentCounters) {
        let Some(link) = &self.link else { return };
        if self.heard {
            sent.send(link, datagram);
            return;
        }
        while self.held.front().is_some_and(|(at, _)| at.elapsed() > HELD_FOR) {
            self.held.pop_front();
        }
        self.held.push_back((Instant::now(), datagram));
    }

    /// Someone can hear you now, and could at the server for half a round trip already: sends
    /// what would have reached it since, so that they don't miss the start of a word.
    fn catch_up(&mut self, sent: &SentCounters) {
        let Some(link) = &self.link else { return };
        let since = round_trip(link).min(HELD_FOR);
        // A burst starts with more than one packet's worth at once, so time alone won't do.
        let mut room = (HELD_FOR.as_millis() * 48) as usize;
        let fits = |(at, datagram): &&(Instant, Vec<u8>)| {
            let samples = datagram.get(2..).and_then(fireside_proto::voice::packet_samples).unwrap_or(0);
            let fits = at.elapsed() <= since && samples <= room;
            room = room.saturating_sub(samples);
            fits
        };
        let skip = self.held.len() - self.held.iter().rev().take_while(fits).count();
        for (_, datagram) in self.held.drain(..).skip(skip) {
            sent.send(link, datagram);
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
    /// Everyone else, to chime when they come and go from your channel, and for whether anyone
    /// in it hears you.
    others: HashMap<SessionId, Other>,
    /// Someone whose voice arrives though they aren't in your channel as far as `others` knows:
    /// the news is still on its way (voice can overtake it), and they can hear you.
    unannounced: Option<SessionId>,
    /// When you moved channel or the last listener went. Voice arriving within [`STRAY`] of it
    /// may only be from before.
    unheard_since: Instant,
    /// The server's soundboard: each sound's clip.
    sounds: HashMap<SoundId, ImageHash>,
}

/// How long after someone's last voice packet was relayed it could still arrive.
const STRAY: Duration = Duration::from_secs(1);

/// Someone else's session.
#[derive(Clone, Copy)]
struct Other {
    channel: Option<ChannelId>,
    deafened: bool,
}

impl From<&UserInfo> for Other {
    fn from(user: &UserInfo) -> Self {
        Self { channel: user.voice_channel, deafened: user.voice.deafened() }
    }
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
    /// Where the microphone currently sends. Used by the capture thread per packet.
    upload: Arc<Mutex<Upload>>,
    sent: Arc<SentCounters>,
    /// Whether the server passes on the sound of what you share: your own mute doesn't matter
    /// for that, a moderator's does.
    #[cfg(not(web))]
    pub passed_on: Arc<AtomicBool>,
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
        let upload: Arc<Mutex<Upload>> = Arc::default();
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
                let event = match crate::voice_messages::event(event) {
                    Ok(event) => return sink(event),
                    Err(other) => other,
                };
                sink(match event {
                    AudioEvent::LocalSpeaking(on) => Event::LocalSpeaking(on),
                    AudioEvent::InputLevel { db, raw_db } => Event::InputLevel { db, raw_db },
                    AudioEvent::Devices { inputs, outputs } => Event::AudioDevices { inputs, outputs },
                    AudioEvent::Error(e) => Event::AudioError(e),
                    AudioEvent::MicError(e) => Event::MicError(e),
                    AudioEvent::StrongSuppressionStopped { too_slow } => Event::StrongSuppressionStopped { too_slow },
                    // Told already.
                    AudioEvent::Recording(_)
                    | AudioEvent::Recorded(_)
                    | AudioEvent::MessagePlaying { .. }
                    | AudioEvent::MessageEnded { .. } => return,
                })
            },
            {
                let (upload, sent) = (upload.clone(), sent.clone());
                move |datagram: Vec<u8>| upload.lock().unwrap().packet(datagram, &sent)
            },
        );
        for (uid, user) in &config.local_users {
            audio.set_local_user(uid.clone(), local_user(*user));
        }
        Self {
            audio,
            conns: Mutex::new(Conns { self_voice, ..Conns::default() }),
            upload,
            sent,
            #[cfg(not(web))]
            passed_on: Arc::default(),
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
                    others: users.iter().filter(|u| u.session != session).map(|u| (u.session, u.into())).collect(),
                    unannounced: None,
                    unheard_since: Instant::now(),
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
        let (mut changed, chime);
        {
            let mut guard = self.conns.lock().unwrap();
            let conns = &mut *guard;
            let Some(c) = conns.by_server.get_mut(&server) else { return };
            // Other people's comings and goings only chime while you can hear the channel.
            let hearing = c.channel.is_some() && !conns.self_voice.1 && !c.state.server_deaf;
            let heard = c.heard();
            (changed, chime) = match msg {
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
                    if user.voice_channel != c.channel {
                        c.unannounced = None;
                        c.unheard_since = Instant::now();
                    }
                    c.channel = user.voice_channel;
                    c.state = user.voice;
                    c.my_roles.clone_from(&user.roles);
                    (changed, cue)
                }
                ServerMsg::UserJoined(user) | ServerMsg::UserUpdated(user) => {
                    self.audio.set_source_uid(Source { server, session: user.session }, user.uid.clone());
                    c.unannounced.take_if(|s| *s == user.session);
                    let before = c.others.insert(user.session, user.into()).and_then(|o| o.channel);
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
                    c.unannounced.take_if(|s| s == session);
                    let before = c.others.remove(session).and_then(|o| o.channel);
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
            };
            if heard && !c.heard() {
                c.unheard_since = Instant::now();
            }
            let newly_heard = !heard && c.heard();
            changed |= heard != c.heard();
            if newly_heard {
                // Before anything slow, like decoding their entry sound: they're listening already.
                self.route(&guard);
                changed = false;
            }
        }
        #[cfg(test)]
        self.meanwhile("before a chime");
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
            Some(Chime::Sound { clip, from }) => {
                if let Some(pcm) = self.sounds.pcm_or_wait(clip, from) {
                    self.audio.play_sound(&pcm, from);
                }
            }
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
        let mut conns = self.conns.lock().unwrap();
        if let Some(c) = conns.by_server.get_mut(&server) {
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
            if c.channel.is_some() && !c.heard() && c.unheard_since.elapsed() > STRAY {
                // Nobody deafened can talk, so they hear you too.
                c.unannounced = Some(session);
                self.route(&conns);
            }
        }
        drop(conns);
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
            heard: c.heard(),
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
        let passed_on = in_voice && may_speak && !server_mute && !server_deaf;
        let transmit = passed_on && !self_mute && !self_deaf;
        let playback = in_voice && !self_deaf && !server_deaf;
        if let Some(c) = target {
            self.audio.set_codec(c.settings());
        }
        // Only the upload stops while nobody hears you: your own speaking indicator doesn't.
        let heard = target.is_some_and(ConnVoice::heard);
        let was_sending = self.audio.may_send();
        let mut upload = self.upload.lock().unwrap();
        let new = target.map(|c| c.conn.clone());
        if upload.link.as_ref().map(link_id) != new.as_ref().map(link_id) {
            self.sent.reset();
            upload.held.clear();
        }
        upload.link = new;
        if heard && transmit && was_sending {
            upload.catch_up(&self.sent);
        }
        upload.heard = heard;
        drop(upload);
        #[cfg(test)]
        self.meanwhile("before telling the engine");
        #[cfg(not(web))]
        self.passed_on.store(passed_on, Ordering::Relaxed);
        self.audio.set_transmit(transmit);
        if !transmit {
            self.upload.lock().unwrap().held.clear();
        }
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

    /// Whether anyone else in your voice channel hears you, by the server's own rule (its
    /// `Hub::voice_peers`): everyone there who isn't deafened. It shows you everyone in a channel
    /// you can see, invisible people and your own other devices included.
    fn heard(&self) -> bool {
        self.channel.is_some()
            && (self.unannounced.is_some() || self.others.values().any(|o| o.channel == self.channel && !o.deafened))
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
pub(crate) mod tests {
    use fireside_proto::{ChannelKind, EVERYONE_ROLE, Overwrite, Role};

    use super::*;

    fn role(id: RoleId, permissions: Permissions) -> Role {
        let (name, position) = (format!("role {id}"), i32::from(id != EVERYONE_ROLE));
        Role {
            id,
            name,
            color: None,
            permissions,
            position,
            hoist: false,
            mentionable: false,
            icon: None,
            color_end: None,
        }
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
    pub(crate) async fn link() -> (Link, [quinn::Endpoint; 2]) {
        let (link, _, endpoints) = link_and_far_end().await;
        (link, endpoints)
    }

    /// A connection on this machine, and the server's end of it.
    pub(crate) async fn link_and_far_end() -> (Link, quinn::Connection, [quinn::Endpoint; 2]) {
        let (server, _) = server();
        let client = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        let (config, _) = crate::tls::client_config(None).unwrap();
        let connecting = client.connect_with(config, server.local_addr().unwrap(), "test").unwrap();
        let accepting = async { server.accept().await.unwrap().await.unwrap() };
        let (link, far) = tokio::join!(connecting, accepting);
        (Link::new(link.unwrap()), far, [server, client])
    }

    /// A server on this machine, and the fingerprint of its certificate.
    pub(crate) fn server() -> (quinn::Endpoint, String) {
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
        let config = quinn::ServerConfig::with_crypto(Arc::new(tls));
        let server = quinn::Endpoint::server(config, "127.0.0.1:0".parse().unwrap()).unwrap();
        (server, hex::encode(<sha2::Sha256 as sha2::Digest>::digest(made.cert.der())))
    }

    /// Someone in a voice channel, free to speak. No device is opened: there are none by these
    /// names.
    async fn in_voice() -> (Arc<Voice>, UserInfo, [quinn::Endpoint; 2]) {
        let (voice, me, _, endpoints) = in_voice_with(&[]).await;
        (voice, me, endpoints)
    }

    /// [`in_voice`] with these others connected, and the server's end of the connection.
    async fn in_voice_with(others: &[UserInfo]) -> (Arc<Voice>, UserInfo, quinn::Connection, [quinn::Endpoint; 2]) {
        let config = AudioConfig {
            input_device: Some("no such microphone".into()),
            output_device: Some("no such speakers".into()),
            ..AudioConfig::default()
        };
        let sounds = ImageStore::sounds(std::env::temp_dir().join("fireside-no-sounds"));
        let voice = Arc::new(Voice::start(&config, (false, false), Arc::new(|_| {}), sounds));
        let me = user(7, Some(1));
        let (link, far, endpoints) = link_and_far_end().await;
        let roles = [role(EVERYONE_ROLE, Permissions::DEFAULT_EVERYONE)];
        let users = [std::slice::from_ref(&me), others].concat();
        voice.connected(1, link, 7, &roles, &[lounge()], &users, &[]);
        assert!(voice.audio.may_send());
        (voice, me, far, endpoints)
    }

    fn user(session: SessionId, voice_channel: Option<ChannelId>) -> UserInfo {
        UserInfo {
            session,
            uid: format!("uid {session}"),
            nickname: format!("user {session}"),
            avatar: None,
            roles: Vec::new(),
            first_seen: 0,
            voice_channel,
            voice: VoiceState::default(),
            security_level: 8,
            profile: Default::default(),
            public_key: [0; 32],
            presence: Default::default(),
            idle: false,
            entry_sound: None,
        }
    }

    /// The microphone's packet number `seq`. Empty ones end a burst.
    fn talk(voice: &Voice, seq: u16, opus: &[u8]) {
        voice.upload.lock().unwrap().packet(fireside_proto::voice::encode_outgoing(seq, opus), &voice.sent);
    }

    /// The sequence number of the next packet the server gets.
    async fn arrives(server: &quinn::Connection) -> u16 {
        let packet = tokio::time::timeout(Duration::from_secs(10), server.read_datagram()).await;
        fireside_proto::voice::decode_outgoing(&packet.expect("nothing arrived").unwrap()).unwrap().0
    }

    /// Makes what's held back too old to send.
    fn forget_held(voice: &Voice) {
        voice.upload.lock().unwrap().held.clear();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn voice_is_only_sent_while_someone_hears_it() {
        // Connected, but not in the channel.
        let (voice, _me, server, _endpoints) = in_voice_with(&[user(8, None), user(9, Some(2))]).await;
        let update = |u: &UserInfo| voice.message(1, &ServerMsg::UserUpdated(u.clone()));
        let deafened = |self_deaf, server_deaf| UserInfo {
            voice: VoiceState { self_deaf, server_deaf, ..Default::default() },
            ..user(8, Some(1))
        };
        let muted = UserInfo {
            voice: VoiceState { self_mute: true, server_mute: true, ..Default::default() },
            ..user(8, Some(1))
        };
        let invisible = UserInfo { presence: fireside_proto::Presence::Invisible, ..user(8, Some(1)) };
        let my_other_device = UserInfo { uid: "uid 7".into(), ..user(8, Some(1)) };
        let mut seq = 0;
        for listener in [muted, invisible, my_other_device, user(8, Some(1))] {
            for unheard in [user(8, None), user(8, Some(2)), deafened(true, false), deafened(false, true)] {
                update(&unheard);
                for _ in 0..50 {
                    talk(&voice, seq, b"alone");
                    seq += 1;
                }
                let stats = voice.stats().unwrap();
                // The microphone carries on as it was.
                assert!(stats.transmit && voice.audio.may_send());
                assert!(!stats.heard && stats.send_errors == 0, "{unheard:?}");
                let sent = stats.voice_sent.packets;
                forget_held(&voice);

                update(&listener);
                talk(&voice, seq, b"heard");
                let stats = voice.stats().unwrap();
                assert!(stats.heard, "{listener:?}");
                assert_eq!(stats.voice_sent.packets, sent + 1);
                // Nothing from before, and the sequence numbers went on meanwhile.
                assert_eq!(arrives(&server).await, seq);
                seq += 1;
            }
        }
        voice.message(1, &ServerMsg::UserLeft { session: 8 });
        assert!(!voice.stats().unwrap().heard);
        voice.message(1, &ServerMsg::UserJoined(user(10, Some(1))));
        assert!(voice.stats().unwrap().heard);
    }

    /// Someone comes in at the server half a round trip before you hear of it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_listener_gets_what_was_said_on_the_way() {
        let (voice, _me, server, _endpoints) = in_voice_with(&[user(8, None)]).await;
        let now = Instant::now();
        // From before the round trip, and from during it however short it is.
        for (seq, at) in [(1, now.checked_sub(Duration::from_secs(5)).unwrap()), (2, now + Duration::from_secs(60))] {
            let datagram = fireside_proto::voice::encode_outgoing(seq, b"hi");
            voice.upload.lock().unwrap().held.push_back((at, datagram));
        }
        voice.message(1, &ServerMsg::UserUpdated(user(8, Some(1))));
        talk(&voice, 3, b"there");
        assert_eq!(voice.stats().unwrap().voice_sent.packets, 2);
        assert_eq!([arrives(&server).await, arrives(&server).await], [2, 3]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_listener_is_sent_to_before_their_chime() {
        let (voice, ..) = in_voice_with(&[user(8, None)]).await;
        let (tx, rx) = std::sync::mpsc::channel();
        let upload = voice.upload.clone();
        let look = Box::new(move || tx.send(upload.lock().unwrap().heard).unwrap());
        voice.meanwhile.lock().unwrap().insert("before a chime", look);
        voice.message(1, &ServerMsg::UserUpdated(user(8, Some(1))));
        assert!(rx.recv().unwrap());
    }

    /// The start of a burst comes with silence and the frame before it, more sound than time.
    #[tokio::test(flavor = "multi_thread")]
    async fn catching_up_fits_a_listeners_jitter_buffer() {
        use fireside_audio::capture::{Controls, Output, Processor};
        use fireside_audio::jitter::JitterBuffer;

        let (voice, _me, server, _endpoints) = in_voice_with(&[user(8, None)]).await;
        let mut processor = Processor::new(VoiceSettings::default(), -40.0, &fireside_audio::mixer::Mixer::new());
        let mut hear = |amplitude: f32, frames: usize, transmit: bool| {
            let sound: Vec<f32> = (0..frames * 960).map(|i| amplitude * (i as f32 * 0.06).sin()).collect();
            let controls = Controls { transmit, threshold_db: -40.0, ..Controls::default() };
            let mut datagrams = Vec::new();
            processor.push(48_000, 1, &sound, &controls, &mut |o| {
                if let Output::Datagram(d) = o {
                    datagrams.push(d);
                }
            });
            datagrams
        };
        // Muting after talking makes the next burst start with silence. Voice activity has to
        // close again first, and then opens on the second frame.
        hear(0.5, 2, true);
        hear(0.0, 50, false);
        hear(0.0, 2, true);
        let burst = hear(0.5, 6, true);
        assert_eq!(burst.len(), 7);
        let fresh = Instant::now() + Duration::from_secs(60);
        voice.upload.lock().unwrap().held.extend(burst.into_iter().map(|d| (fresh, d)));
        voice.message(1, &ServerMsg::UserUpdated(user(8, Some(1))));
        for datagram in hear(0.5, 10, true) {
            voice.upload.lock().unwrap().packet(datagram, &voice.sent);
        }

        let mut jitter = JitterBuffer::new();
        let sent = voice.stats().unwrap().voice_sent.packets;
        assert_eq!(sent, 4 + 10);
        for n in 0..sent {
            let packet = server.read_datagram().await.unwrap();
            let (seq, opus) = fireside_proto::voice::decode_outgoing(&packet).unwrap();
            // The first four come at once, the next before any is played, the rest as they are.
            if n > 4 {
                jitter.pop();
            }
            jitter.push(seq, opus.to_vec());
        }
        assert_eq!(jitter.dropped, 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn what_was_said_before_muting_stays_unsent() {
        let (voice, ..) = in_voice_with(&[user(8, None)]).await;
        talk(&voice, 1, b"secret");
        assert_eq!(voice.upload.lock().unwrap().held.len(), 1);
        voice.set_self_voice(true, false);
        assert!(voice.upload.lock().unwrap().held.is_empty());
        voice.set_self_voice(false, false);
        voice.message(1, &ServerMsg::UserUpdated(user(8, Some(1))));
        assert_eq!(voice.stats().unwrap().voice_sent.packets, 0);
    }

    /// Voice doesn't wait for the control stream, so it can be the first sign of someone.
    #[tokio::test(flavor = "multi_thread")]
    async fn whoever_you_hear_hears_you() {
        let (voice, _me, _server, _endpoints) = in_voice_with(&[]).await;
        let heard = || voice.stats().unwrap().heard;
        let a_while_passes = || {
            let mut conns = voice.conns.lock().unwrap();
            let c = conns.by_server.get_mut(&1).unwrap();
            c.unheard_since = c.unheard_since.checked_sub(STRAY * 2).unwrap();
        };
        a_while_passes();
        voice.received(1, 8, 0, b"hello?");
        assert!(heard());
        talk(&voice, 0, b"hi");
        assert_eq!(voice.stats().unwrap().voice_sent.packets, 1);
        voice.message(1, &ServerMsg::UserJoined(user(8, Some(1))));
        assert!(heard());
        // They leave, with their last packets just behind the news.
        voice.message(1, &ServerMsg::UserUpdated(user(8, None)));
        voice.received(1, 8, 1, b"bye");
        assert!(!heard());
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

    /// What you share is heard whatever you do with your microphone, but not when a moderator
    /// silences you or you leave.
    #[tokio::test(flavor = "multi_thread")]
    async fn shared_sound_goes_by_the_servers_rules_only() {
        let (voice, me, _endpoints) = in_voice().await;
        let passed_on = || voice.passed_on.load(Ordering::Relaxed);
        assert!(passed_on());
        voice.set_self_voice(true, true);
        voice.audio.set_monitor(true);
        assert!(passed_on() && !voice.audio.may_send());
        for silenced in [
            VoiceState { server_mute: true, ..VoiceState::default() },
            VoiceState { server_deaf: true, ..VoiceState::default() },
        ] {
            voice.message(1, &ServerMsg::UserUpdated(UserInfo { voice: silenced, ..me.clone() }));
            assert!(!passed_on());
            voice.message(1, &ServerMsg::UserUpdated(me.clone()));
            assert!(passed_on() && !voice.audio.may_send());
        }
        voice.message(1, &ServerMsg::RolesUpdated(vec![role(EVERYONE_ROLE, Permissions::NONE)]));
        assert!(!passed_on());
        voice.message(1, &ServerMsg::RolesUpdated(vec![role(EVERYONE_ROLE, Permissions::DEFAULT_EVERYONE)]));
        assert!(passed_on());
        voice.message(1, &ServerMsg::UserUpdated(UserInfo { voice_channel: None, ..me }));
        assert!(!passed_on());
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
