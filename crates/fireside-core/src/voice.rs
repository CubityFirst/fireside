//! Connects the audio engine to the server connections: which connection the microphone goes
//! to, whether transmitting and playback are allowed, which codec settings apply, and who each
//! voice sender is.

//!
//! The browser build has no audio engine yet: only the settings and stats types are there.

use std::collections::BTreeMap;
#[cfg(not(web))]
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
#[cfg(not(web))]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(not(web))]
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(not(web))]
use fireside_audio::{Audio, AudioEvent, AudioSettings, Cue, Source, TransmitMode};
use fireside_proto::VoiceSettings;
#[cfg(not(web))]
use fireside_proto::{Channel, ChannelId, ServerMsg, SessionId, UserInfo, VoiceState};

use crate::ServerId;
use crate::store::{self, LocalUser, VoiceMode};
#[cfg(not(web))]
use crate::{Event, Sink};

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

#[cfg(not(web))]
pub(crate) fn transmit_mode(mode: VoiceMode) -> TransmitMode {
    match mode {
        VoiceMode::VoiceActivity => TransmitMode::VoiceActivity,
        VoiceMode::PushToTalk => TransmitMode::PushToTalk,
    }
}

#[cfg(not(web))]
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
    pub remote: SocketAddr,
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

#[cfg(not(web))]
/// Outgoing voice counters, updated from the capture thread.
#[derive(Default)]
struct SentCounters {
    packets: AtomicU64,
    bytes: AtomicU64,
    errors: AtomicU64,
}

#[cfg(not(web))]
impl SentCounters {
    fn reset(&self) {
        for counter in [&self.packets, &self.bytes, &self.errors] {
            counter.store(0, Ordering::Relaxed);
        }
    }
}

#[cfg(not(web))]
/// Voice-relevant state of one live connection.
struct ConnVoice {
    conn: quinn::Connection,
    session: SessionId,
    channel: Option<ChannelId>,
    /// When the user last joined a voice channel here; the newest one gets the microphone.
    joined: u64,
    state: VoiceState,
    channels: HashMap<ChannelId, VoiceSettings>,
    received: Traffic,
    lost: u64,
    /// Last sequence number from each sender, for counting gaps.
    last_seq: HashMap<SessionId, u16>,
    /// Everyone else's voice channel, to chime when they come and go from yours.
    others: HashMap<SessionId, Option<ChannelId>>,
}

#[cfg(not(web))]
/// The audio engine plus everything needed to decide where voice goes.
pub(crate) struct Voice {
    pub audio: Audio,
    conns: Mutex<Conns>,
    /// Connection the microphone currently sends to. Read by the capture thread per packet.
    target: Arc<Mutex<Option<quinn::Connection>>>,
    sent: Arc<SentCounters>,
    /// `(self_mute, self_deaf)` as of the last [`Self::route`].
    self_voice: Mutex<(bool, bool)>,
}

#[cfg(not(web))]
#[derive(Default)]
struct Conns {
    by_server: HashMap<ServerId, ConnVoice>,
    joins: u64,
}

#[cfg(not(web))]
impl Voice {
    pub fn start(config: &AudioConfig, sink: Sink) -> Self {
        let target: Arc<Mutex<Option<quinn::Connection>>> = Arc::default();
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
                        // Fire and forget: a full send buffer just drops the frame.
                        if conn.send_datagram(datagram.into()).is_ok() {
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
        Self { audio, conns: Mutex::default(), target, sent, self_voice: Mutex::default() }
    }

    /// A connection was established.
    pub fn connected(
        &self,
        server: ServerId,
        conn: quinn::Connection,
        session: SessionId,
        channels: &[Channel],
        users: &[UserInfo],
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
                    channels: channel_settings(channels),
                    received: Traffic::default(),
                    lost: 0,
                    last_seq: HashMap::new(),
                    others: users
                        .iter()
                        .filter(|u| u.session != session)
                        .map(|u| (u.session, u.voice_channel))
                        .collect(),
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
        let (changed, cue) = {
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
                        (before, Some(now)) if before != Some(now) => Some(Cue::Join),
                        (Some(_), None) => Some(Cue::Leave),
                        _ => None,
                    };
                    let changed = (c.channel, c.state) != (user.voice_channel, user.voice);
                    c.channel = user.voice_channel;
                    c.state = user.voice;
                    (changed, cue)
                }
                ServerMsg::UserJoined(user) | ServerMsg::UserUpdated(user) => {
                    self.audio.set_source_uid(Source { server, session: user.session }, user.uid.clone());
                    let before = c.others.insert(user.session, user.voice_channel).flatten();
                    let mine = c.channel;
                    let cue = if !hearing || before == user.voice_channel {
                        None
                    } else if user.voice_channel == mine {
                        Some(Cue::PeerJoin)
                    } else if before == mine {
                        Some(Cue::PeerLeave)
                    } else {
                        None
                    };
                    (false, cue)
                }
                ServerMsg::UserLeft { session } => {
                    self.audio.remove_source(Source { server, session: *session });
                    c.last_seq.remove(session);
                    let before = c.others.remove(session).flatten();
                    (false, (hearing && before.is_some() && before == c.channel).then_some(Cue::PeerLeave))
                }
                ServerMsg::ChannelsUpdated(channels) => {
                    c.channels = channel_settings(channels);
                    (true, None)
                }
                _ => (false, None),
            }
        };
        // Before routing: a leave chime has to claim the speakers before playback stops.
        if let Some(cue) = cue {
            self.audio.play_cue(cue);
        }
        if changed {
            self.route(self_voice);
        }
    }

    /// A connection ended. `conn` is its [`quinn::Connection::stable_id`], so an old connection
    /// winding down after a reconnect doesn't unregister its replacement.
    pub fn disconnected(&self, server: ServerId, conn: usize, self_voice: (bool, bool)) {
        {
            let mut conns = self.conns.lock().unwrap();
            if conns.by_server.get(&server).is_none_or(|c| c.conn.stable_id() != conn) {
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
        let quic = c.conn.stats();
        let state = c.state;
        let (self_mute, self_deaf) = *self.self_voice.lock().unwrap();
        Some(VoiceStats {
            server,
            remote: c.conn.remote_address(),
            local_ip: c.conn.local_ip(),
            rtt: quic.path.rtt,
            min_rtt: quic.path.min_rtt,
            codec: c.channel.and_then(|id| c.channels.get(&id)).copied().unwrap_or_default().clamped(),
            transmit: !(self_mute || self_deaf || state.server_mute || state.server_deaf),
            voice_sent: Traffic {
                packets: self.sent.packets.load(Ordering::Relaxed),
                bytes: self.sent.bytes.load(Ordering::Relaxed),
            },
            voice_received: c.received,
            voice_lost: c.lost,
            send_errors: self.sent.errors.load(Ordering::Relaxed),
            udp_sent: Traffic { packets: quic.udp_tx.datagrams, bytes: quic.udp_tx.bytes },
            udp_received: Traffic { packets: quic.udp_rx.datagrams, bytes: quic.udp_rx.bytes },
            quic_sent: quic.path.sent_packets,
            quic_lost: quic.path.lost_packets,
            congestion_window: quic.path.cwnd,
            mtu: quic.path.current_mtu,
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
        let transmit = in_voice && !self_mute && !self_deaf && !server_mute && !server_deaf;
        let playback = in_voice && !self_deaf && !server_deaf;
        if let Some(c) = target {
            let settings = c.channel.and_then(|id| c.channels.get(&id)).copied().unwrap_or_default();
            self.audio.set_codec(settings);
        }
        *self.self_voice.lock().unwrap() = (self_mute, self_deaf);
        let mut current = self.target.lock().unwrap();
        let new = target.map(|c| c.conn.clone());
        if current.as_ref().map(quinn::Connection::stable_id) != new.as_ref().map(quinn::Connection::stable_id) {
            self.sent.reset();
        }
        *current = new;
        drop(current);
        drop(conns);
        self.audio.set_transmit(transmit);
        self.audio.set_playback(playback);
    }
}

#[cfg(not(web))]
/// A jump in a sender's sequence numbers bigger than this is a restart, not loss.
const MAX_GAP: u16 = 100;

/// How often [`crate::Event::VoiceStats`] reports while watched.
pub(crate) const STATS_EVERY: Duration = Duration::from_secs(1);

#[cfg(not(web))]
fn channel_settings(channels: &[Channel]) -> HashMap<ChannelId, VoiceSettings> {
    channels.iter().map(|c| (c.id, c.voice)).collect()
}
