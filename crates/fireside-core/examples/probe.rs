//! Headless client for testing a server end to end.
//!
//! ```text
//! cargo run -p fireside-core --example probe -- "fireside://localhost:7710?fp=..." [privilege-key]
//! ```
//!
//! Connects with the identity in `FIRESIDE_HOME` (or the normal config dir), prints every event,
//! joins the first voice channel, posts a message in the first text channel, fetches history
//! and disconnects.
//!
//! - `PROBE_AVATAR=pic.png` sets that profile picture first.
//! - `PROBE_ADMIN=1` also renames the first voice channel, sets it to Opus Music at 96 kbps with a
//!   topic, moves it above every category, creates a "Probed" category, and server-mutes itself
//!   (needs the admin group). `PROBE_VOICE=voice:64` or `music:510` picks other channel settings.
//! - `PROBE_STATS=5` stays in voice (self-muted) for 5 seconds printing call stats, then leaves.
//!   With `PROBE_TALK=1` it isn't muted but holds push-to-talk instead, sending the microphone
//!   (silence included) the whole time.
//! - `PROBE_BIO="..."`, `PROBE_LINKS="label|https://a.example;|https://b.example"` and
//!   `PROBE_BANNER=e07a3b` set the profile details first.
//! - `PROBE_WAIT=5` stays connected 5 seconds after the history arrives, printing what others do.
//! - `PROBE_LIVE_BIO="..."` changes the bio once connected, so others get a `UserUpdated`.
//! - `PROBE_FETCH_UID=<uid>` asks what the server remembers about that identity (comma-separated
//!   for several).
//! - `PROBE_BAD_PROFILE=1` also sends a `SetProfile` with a `javascript:` link, which the server
//!   should refuse with an `Error`.

use std::sync::mpsc;
use std::time::Duration;

use fireside_core::{Command, Event, ServerEvent, invite, store};
use fireside_proto::{
    AdminAction, ChannelKind, ClientMsg, ProfileLink, ServerMsg, UserProfile, VoiceCodec, VoiceSettings,
};

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()))
        .init();
    let mut args = std::env::args().skip(1);
    let link = args.next().unwrap_or_else(|| format!("localhost:{}", fireside_proto::DEFAULT_PORT));
    let mut invite = invite::parse(&link).map_err(anyhow::Error::msg)?;
    if let Some(key) = args.next() {
        invite.privilege_key = Some(key);
    }

    let paths = store::Paths::locate()?;
    let identity = store::load_or_create_identity(&paths.identity())?;
    println!("identity {} (level {}) as {:?}", identity.uid(), identity.security_level(), identity.nickname);

    let stats_secs: Option<u64> = std::env::var("PROBE_STATS").ok().and_then(|s| s.parse().ok());
    let talk = stats_secs.is_some() && std::env::var_os("PROBE_TALK").is_some();
    let voice = match std::env::var("PROBE_VOICE").ok().as_deref().and_then(|v| v.split_once(':')) {
        Some((codec, kbps)) => VoiceSettings {
            codec: if codec == "voice" { VoiceCodec::OpusVoice } else { VoiceCodec::OpusMusic },
            bitrate: kbps.parse::<u32>()? * 1000,
        },
        None => VoiceSettings { codec: VoiceCodec::OpusMusic, bitrate: 96_000 },
    };
    let (tx, rx) = mpsc::channel();
    let config = fireside_core::CoreConfig {
        identity,
        paths,
        auto_update_check: false,
        self_mute: stats_secs.is_some() && !talk,
        self_deaf: false,
        audio: fireside_core::AudioConfig {
            mode: if talk { store::VoiceMode::PushToTalk } else { store::VoiceMode::VoiceActivity },
            ..Default::default()
        },
    };
    let core = fireside_core::start(config, move |e| {
        let _ = tx.send(e);
    });
    if talk {
        core.send(Command::PushToTalk(true));
    }
    if let Some(path) = std::env::var_os("PROBE_AVATAR") {
        core.send(Command::SetAvatar(Some(std::fs::read(path)?)));
    }
    if let Some(details) = profile_from_env() {
        core.send(Command::SetProfileDetails(details));
    }
    let wait_secs: Option<u64> = std::env::var("PROBE_WAIT").ok().and_then(|s| s.parse().ok());
    let bad_profile = std::env::var_os("PROBE_BAD_PROFILE").is_some();
    let live_bio = std::env::var("PROBE_LIVE_BIO").ok();
    let fetch_uids = std::env::var("PROBE_FETCH_UID").unwrap_or_default();
    let admin = std::env::var_os("PROBE_ADMIN").is_some();
    core.send(Command::Connect {
        server: 1,
        address: invite.address,
        fingerprint: invite.fingerprint,
        privilege_key: invite.privilege_key,
    });

    let deadline =
        std::time::Instant::now() + Duration::from_secs(10 + stats_secs.unwrap_or(0) + wait_secs.unwrap_or(0));
    while let Ok(event) = rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) {
        match &event {
            Event::ImageReady { hash, bytes } => {
                println!("ImageReady {} ({} bytes)", fireside_proto::image::to_hex(hash), bytes.len());
                continue;
            }
            _ => println!("{event:?}"),
        }
        let Event::Server { event, .. } = event else { continue };
        match event {
            ServerEvent::Connected { session, channels, .. } => {
                for uid in fetch_uids.split(',').filter(|u| !u.is_empty()) {
                    core.send(Command::Send { server: 1, msg: ClientMsg::FetchUser { uid: uid.to_owned() } });
                }
                if let Some(bio) = &live_bio {
                    core.send(Command::SetProfileDetails(UserProfile { bio: bio.clone(), ..Default::default() }));
                }
                if bad_profile {
                    let profile = UserProfile {
                        links: vec![ProfileLink { label: "x".into(), url: "javascript:alert(1)".into() }],
                        ..Default::default()
                    };
                    let msg = ClientMsg::SetProfile { nickname: "probe".into(), avatar: None, profile };
                    core.send(Command::Send { server: 1, msg });
                }
                if let Some(v) = channels.iter().find(|c| c.kind == ChannelKind::Voice) {
                    core.send(Command::Send { server: 1, msg: ClientMsg::JoinVoice { channel: v.id } });
                    if stats_secs.is_some() {
                        core.send(Command::WatchVoiceStats(true));
                    }
                    if admin {
                        let rename = AdminAction::UpdateChannel {
                            channel: v.id,
                            name: format!("{} (probed)", v.name),
                            voice,
                            topic: "set by probe".into(),
                            slow_mode_secs: 0,
                        };
                        core.send(Command::Send { server: 1, msg: ClientMsg::Admin(rename) });
                        let category = AdminAction::CreateCategory { name: "Probed".into() };
                        core.send(Command::Send { server: 1, msg: ClientMsg::Admin(category) });
                        let up = AdminAction::MoveChannel { channel: v.id, category: None, index: 0 };
                        core.send(Command::Send { server: 1, msg: ClientMsg::Admin(up) });
                        let mute = AdminAction::SetUserVoice { session, server_mute: true, server_deaf: false };
                        core.send(Command::Send { server: 1, msg: ClientMsg::Admin(mute) });
                    }
                }
                if let Some(t) = channels.iter().find(|c| c.kind == ChannelKind::Text) {
                    core.send(Command::Send {
                        server: 1,
                        msg: ClientMsg::SendText { channel: t.id, body: "hello from probe".into() },
                    });
                    core.send(Command::Send { server: 1, msg: ClientMsg::FetchHistory { channel: t.id } });
                }
            }
            ServerEvent::Message(ServerMsg::History { .. }) if stats_secs.is_none() && wait_secs.is_none() => {
                core.send(Command::Disconnect { server: 1 });
            }
            ServerEvent::Disconnected { .. } | ServerEvent::Rejected(_) => break,
            _ => {}
        }
    }
    if wait_secs.is_some() {
        core.send(Command::Disconnect { server: 1 });
    }
    if stats_secs.is_some() {
        core.send(Command::Send { server: 1, msg: ClientMsg::LeaveVoice });
        // Long enough for the leave chime.
        std::thread::sleep(Duration::from_millis(800));
        core.send(Command::Disconnect { server: 1 });
    }
    std::thread::sleep(Duration::from_millis(200));
    Ok(())
}

/// Profile details from `PROBE_BIO`, `PROBE_LINKS` and `PROBE_BANNER`, if any is set.
fn profile_from_env() -> Option<UserProfile> {
    let bio = std::env::var("PROBE_BIO").ok();
    let links = std::env::var("PROBE_LINKS").ok();
    let banner = std::env::var("PROBE_BANNER").ok();
    if bio.is_none() && links.is_none() && banner.is_none() {
        return None;
    }
    let links = links
        .iter()
        .flat_map(|l| l.split(';'))
        .filter(|l| !l.is_empty())
        .map(|l| {
            let (label, url) = l.split_once('|').unwrap_or(("", l));
            ProfileLink { label: label.into(), url: url.into() }
        })
        .collect();
    let banner = banner.and_then(|hex| u32::from_str_radix(hex.trim_start_matches('#'), 16).ok()).map(|v| {
        let [_, r, g, b] = v.to_be_bytes();
        [r, g, b]
    });
    Some(UserProfile { bio: bio.unwrap_or_default(), banner, links })
}
