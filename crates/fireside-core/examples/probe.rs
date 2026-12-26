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
//! - `PROBE_ADMIN=1` also renames the first voice channel, sets it to `PROBE_VOICE` kbps
//!   (default 96) with a topic, moves it above every category, creates a "Probed" category, server-mutes itself and
//!   lists the members (needs the matching permissions, e.g. the built-in administrator role).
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
//! - `PROBE_SHARE=pattern` shares a generated 1920x1080 test picture in the voice channel
//!   (`pattern:1280x720` for another size); `PROBE_SHARE=screen` shares the first monitor for
//!   real (only point that at a test server you run yourself). `PROBE_FPS` (default 30) and
//!   `PROBE_RES` (`720p`, `1080p`, `1440p`, `source`; default 1080p) pick the settings. Prints how
//!   many pictures the share's own preview got, and how many differed from the one before.
//!   `PROBE_SOUND=1` sends sound with it: a generated tone for the pattern (monitors have none).
//!   `PROBE_HARDWARE=0` keeps all encoding and decoding on the processor.
//! - `PROBE_CAMERAS=2` also sends that many cameras (generated 1280x720 pictures, streams 1, 2,
//!   ...); `PROBE_CAMERAS=device:0` turns on the first real camera instead.
//! - `PROBE_WATCH=1` watches every stream others send in the voice channel and prints what each
//!   receives every second. `PROBE_SNAPSHOT=out.ppm` saves the last picture it decoded.
//! - `PROBE_SECS=30` keeps a sharing or watching probe connected that long (default 15).
//! - `PROBE_UPDATE=check` asks the server whether a newer release of it is out, and
//!   `PROBE_UPDATE=install` has it install one and restart (see `fireside-server`'s `update`).
//!   Both need the administrator role, so pass a privilege key. The probe then does only that:
//!   it stays out of voice, posts nothing and disconnects once the server answers. Only point
//!   `install` at a test server you run yourself.

use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use fireside_core::video::{Large, Mirrored, Resolution, RunId, SelfView, VideoOutput, VideoTarget};
use fireside_core::{Command, Event, ServerEvent, invite, store};
use fireside_proto::{
    AdminAction, ChannelKind, ClientMsg, ProfileLink, ServerMsg, ServerUpdateState, UserProfile, VoiceSettings,
};

/// Pictures the share's own preview got.
#[derive(Default)]
struct Previews {
    shown: u32,
    /// Different from the one before.
    changed: u32,
    size: (u32, u32),
    last: Vec<u8>,
}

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
    let voice = match std::env::var("PROBE_VOICE").ok() {
        Some(v) => VoiceSettings::new(v.parse::<u32>()? * 1000),
        None => VoiceSettings::new(96_000),
    };
    let share = std::env::var("PROBE_SHARE").ok();
    let cameras: Vec<VideoTarget> = match std::env::var("PROBE_CAMERAS").ok() {
        Some(device) if device.starts_with("device:") => {
            let n: usize = device["device:".len()..].parse()?;
            let list = fireside_video::camera::list().map_err(anyhow::Error::msg)?;
            let camera = list.into_iter().nth(n).ok_or_else(|| anyhow::anyhow!("no camera {n}"))?;
            println!("turning on {}", camera.name);
            vec![VideoTarget::Camera(camera.id)]
        }
        Some(count) => (0..count.parse::<usize>()?)
            .map(|_| VideoTarget::TestPattern { width: 1280, height: 720, camera: true })
            .collect(),
        None => Vec::new(),
    };
    let watch = std::env::var_os("PROBE_WATCH").is_some();
    let video_secs: Option<u64> = (share.is_some() || !cameras.is_empty() || watch)
        .then(|| std::env::var("PROBE_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(15));
    let fps: u32 = std::env::var("PROBE_FPS").ok().and_then(|s| s.parse().ok()).unwrap_or(30);
    let resolution = match std::env::var("PROBE_RES").as_deref() {
        Ok("720p") => Resolution::P720,
        Ok("1440p") => Resolution::P1440,
        Ok("source") => Resolution::Source,
        _ => Resolution::P1080,
    };
    let target = match share.as_deref() {
        Some("screen") => {
            let sources = fireside_video::capture::list_sources().map_err(anyhow::Error::msg)?;
            let first = sources.into_iter().next().ok_or_else(|| anyhow::anyhow!("no monitors"))?;
            println!("sharing {} ({}x{})", first.name, first.width, first.height);
            Some(VideoTarget::Screen { source: first.id, size: (first.width, first.height) })
        }
        Some(pattern) => {
            let size = pattern.strip_prefix("pattern:").and_then(|s| s.split_once('x'));
            let (w, h) = size.and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?))).unwrap_or((1920, 1080));
            Some(VideoTarget::TestPattern { width: w, height: h, camera: false })
        }
        None => None,
    };
    let snapshot = std::env::var_os("PROBE_SNAPSHOT");
    let last_picture: Arc<Mutex<Option<fireside_core::video::Picture>>> = Arc::default();
    let previews: Arc<Mutex<Previews>> = Arc::default();
    let mut my_session = None;
    let mut sharing = false;
    let mut watching = std::collections::HashSet::new();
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
    let hardware = std::env::var("PROBE_HARDWARE").as_deref() != Ok("0");
    core.send(Command::SetHardwareEncoding(hardware));
    core.send(Command::SetHardwareDecoding(hardware));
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
    let update = std::env::var("PROBE_UPDATE").ok();
    core.send(Command::Connect {
        server: 1,
        address: invite.address,
        fingerprint: invite.fingerprint,
        privilege_key: invite.privilege_key,
    });

    // An update downloads the server, and the browser client if the server hosts one.
    let update_secs = if update.is_some() { 300 } else { 0 };
    let deadline = std::time::Instant::now()
        + Duration::from_secs(
            10 + stats_secs.unwrap_or(0) + wait_secs.unwrap_or(0) + video_secs.unwrap_or(0) + update_secs,
        );
    while let Ok(event) = rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) {
        match &event {
            Event::ImageReady { hash, bytes } => {
                println!("ImageReady {} ({} bytes)", fireside_proto::image::to_hex(hash), bytes.len());
                continue;
            }
            Event::Sharing(status) => {
                let st = &status.stats;
                println!(
                    "SEND #{} {}x{} (from {}x{}) {:.1} fps {} kbps (target {}) keyframes {} skipped {} encode {:.1} ms on the {} in{}{} viewers {}",
                    status.stream,
                    st.width,
                    st.height,
                    st.source_width,
                    st.source_height,
                    st.fps,
                    st.bitrate / 1000,
                    st.target_bitrate / 1000,
                    st.keyframes,
                    st.skipped,
                    st.encode_ms,
                    if st.hardware { "graphics card" } else { "processor" },
                    if st.av1 { " AV1" } else { "" },
                    if st.h264 { " H.264" } else { "" },
                    status.viewers
                );
                println!("SOUND #{} {:?}", status.stream, status.sound);
                if status.stream == fireside_proto::video::SCREEN_STREAM {
                    let seen = previews.lock().unwrap();
                    println!(
                        "PREVIEW {} pictures {} changed, {}x{}",
                        seen.shown, seen.changed, seen.size.0, seen.size.1
                    );
                }
                continue;
            }
            Event::WatchStats { session, stream, stats, .. } => {
                println!(
                    "WATCH {session}#{stream} {}x{} {:.1} fps {} kbps latency {} frames {} keyframe requests {} on the {} in {}",
                    stats.width,
                    stats.height,
                    stats.fps,
                    stats.bitrate / 1000,
                    stats.latency_ms.map_or("?".into(), |ms| format!("{ms:.1} ms")),
                    stats.frames,
                    stats.keyframe_requests,
                    if stats.hardware { "graphics card" } else { "processor" },
                    if stats.av1 { "AV1" } else { "H.264" }
                );
                if let Some(sound) = stats.sound {
                    println!("SOUND {session}#{stream} {sound:?}");
                }
                continue;
            }
            _ => println!("{event:?}"),
        }
        let Event::Server { event, .. } = event else { continue };
        match event {
            ServerEvent::Message(ServerMsg::UserUpdated(user))
                if Some(user.session) == my_session && user.voice_channel.is_some() && !sharing =>
            {
                // In voice now: share and turn cameras on.
                sharing = true;
                if let Some(target) = target.clone() {
                    let stream = fireside_proto::video::SCREEN_STREAM;
                    let seen = previews.clone();
                    let output = VideoOutput(Arc::new(move |picture| {
                        let mut seen = seen.lock().unwrap();
                        seen.shown += 1;
                        seen.changed += u32::from(seen.last != picture.rgba);
                        seen.size = (picture.width, picture.height);
                        Some(std::mem::replace(&mut seen.last, picture.rgba))
                    }));
                    let preview = Some(SelfView { output, large: Large::default() });
                    let (run, sound) = (RunId::new(), std::env::var_os("PROBE_SOUND").is_some());
                    let mirrored = Mirrored::default();
                    core.send(Command::StartVideo {
                        run,
                        server: 1,
                        stream,
                        target,
                        fps,
                        resolution,
                        mirrored,
                        preview,
                        sound,
                    });
                }
                for (i, target) in cameras.iter().enumerate() {
                    core.send(Command::StartVideo {
                        run: RunId::new(),
                        server: 1,
                        stream: 1 + i as u8,
                        target: target.clone(),
                        fps: 30,
                        resolution: Resolution::P720,
                        mirrored: Mirrored::default(),
                        preview: None,
                        sound: false,
                    });
                }
            }
            ServerEvent::Message(ServerMsg::VideoStreams(streams)) if watch => {
                for st in streams.iter().filter(|s| Some(s.session) != my_session) {
                    if !watching.insert((st.session, st.stream)) {
                        continue;
                    }
                    let last = last_picture.clone();
                    let output = VideoOutput(Arc::new(move |picture| {
                        let spare = last.lock().unwrap().replace(picture);
                        spare.map(|p| p.rgba)
                    }));
                    let (session, stream, volume) = (st.session, st.stream, Default::default());
                    core.send(Command::WatchVideo { server: 1, session, stream, output, volume });
                }
            }
            ServerEvent::Connected { session, channels, roles, users, .. } => {
                if let Some(me) = users.iter().find(|u| u.session == session) {
                    let names: Vec<&str> = me.permissions(&roles).iter().map(|p| p.key).collect();
                    println!("roles {:?}, permissions {names:?}", me.roles);
                }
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
                my_session = Some(session);
                if let Some(mode) = &update {
                    let action = AdminAction::ServerUpdate { install: mode == "install" };
                    core.send(Command::Send { server: 1, msg: ClientMsg::Admin(action) });
                    continue;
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
                        // Needs ASSIGN_ROLES; answered with Members.
                        core.send(Command::Send { server: 1, msg: ClientMsg::FetchMembers });
                    }
                }
                if let Some(t) = channels.iter().find(|c| c.kind == ChannelKind::Text) {
                    core.send(Command::Send {
                        server: 1,
                        msg: ClientMsg::SendText {
                            channel: t.id,
                            body: "hello from probe".into(),
                            pings: Vec::new(),
                            role_pings: Vec::new(),
                            reply_to: None,
                            attachments: Vec::new(),
                        },
                    });
                    core.send(Command::Send { server: 1, msg: ClientMsg::FetchHistory { channel: t.id } });
                }
            }
            ServerEvent::Message(ServerMsg::History { .. })
                if stats_secs.is_none() && wait_secs.is_none() && video_secs.is_none() && update.is_none() =>
            {
                core.send(Command::Disconnect { server: 1 });
            }
            // Installing is the only state with more to come.
            ServerEvent::Message(ServerMsg::ServerUpdate(state))
                if update.is_some() && !matches!(state, ServerUpdateState::Installing { .. }) =>
            {
                core.send(Command::Disconnect { server: 1 });
            }
            ServerEvent::Disconnected { .. } | ServerEvent::Rejected(_) => break,
            _ => {}
        }
    }
    if let (Some(path), Some(picture)) = (snapshot, last_picture.lock().unwrap().take()) {
        // Binary PPM: no image library needed.
        let mut ppm = format!("P6\n{} {}\n255\n", picture.width, picture.height).into_bytes();
        ppm.extend(picture.rgba.as_chunks::<4>().0.iter().flat_map(|p| [p[0], p[1], p[2]]));
        std::fs::write(&path, ppm)?;
        println!("saved the last picture to {}", std::path::Path::new(&path).display());
    }
    if sharing {
        for stream in 0..=cameras.len() as u8 {
            core.send(Command::StopVideo { stream });
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    if wait_secs.is_some() {
        core.send(Command::Disconnect { server: 1 });
    }
    if stats_secs.is_some() || video_secs.is_some() {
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
