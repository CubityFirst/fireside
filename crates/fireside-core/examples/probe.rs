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
//!   (needs the admin group).
//! - `PROBE_STATS=5` stays in voice (self-muted) for 5 seconds printing call stats, then leaves.

use std::sync::mpsc;
use std::time::Duration;

use fireside_core::{Command, Event, ServerEvent, invite, store};
use fireside_proto::{AdminAction, ChannelKind, ClientMsg, ServerMsg, VoiceCodec, VoiceSettings};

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
    let (tx, rx) = mpsc::channel();
    let config = fireside_core::CoreConfig {
        identity,
        paths,
        auto_update_check: false,
        self_mute: stats_secs.is_some(),
        self_deaf: false,
        audio: Default::default(),
    };
    let core = fireside_core::start(config, move |e| {
        let _ = tx.send(e);
    });
    if let Some(path) = std::env::var_os("PROBE_AVATAR") {
        core.send(Command::SetAvatar(Some(std::fs::read(path)?)));
    }
    let admin = std::env::var_os("PROBE_ADMIN").is_some();
    core.send(Command::Connect {
        server: 1,
        address: invite.address,
        fingerprint: invite.fingerprint,
        privilege_key: invite.privilege_key,
    });

    let deadline = std::time::Instant::now() + Duration::from_secs(10 + stats_secs.unwrap_or(0));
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
                if let Some(v) = channels.iter().find(|c| c.kind == ChannelKind::Voice) {
                    core.send(Command::Send { server: 1, msg: ClientMsg::JoinVoice { channel: v.id } });
                    if stats_secs.is_some() {
                        core.send(Command::WatchVoiceStats(true));
                    }
                    if admin {
                        let voice = VoiceSettings { codec: VoiceCodec::OpusMusic, bitrate: 96_000 };
                        let rename = AdminAction::UpdateChannel {
                            channel: v.id,
                            name: format!("{} (probed)", v.name),
                            voice,
                            topic: "set by probe".into(),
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
            ServerEvent::Message(ServerMsg::History { .. }) if stats_secs.is_none() => {
                core.send(Command::Disconnect { server: 1 });
            }
            ServerEvent::Disconnected { .. } | ServerEvent::Rejected(_) => break,
            _ => {}
        }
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
