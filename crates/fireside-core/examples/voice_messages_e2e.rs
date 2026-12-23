//! End-to-end test of voice messages against a running server, with two identities.
//!
//! ```text
//! cargo run -p fireside-core --example voice_messages_e2e -- "fireside://localhost:7799?fp=..." \
//!     <scratch dir> <the server's data dir>
//! ```
//!
//! Uses `<scratch dir>/alice` and `<scratch dir>/bob` as the clients' data directories. All sound
//! is made up: no microphone or speakers are opened. Start with an empty server. It checks:
//!
//! 1. **before sending:** recording and listening back put nothing on the server.
//! 2. **direct message:** Bob, offline meanwhile, hears what Alice recorded. Neither the sound nor
//!    its name, length or waveform are anywhere in the server's data directory.
//! 3. **channel:** Bob hears what Alice recorded.
//! 4. **voice channel:** the same in one's chat, with Alice in its call. (Skipped on servers from
//!    before those.)
//! 5. **damaged files:** cut short, changed or made up, they arrive and don't play.

use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use fireside_core::dm::{Conversation, DmCommand, DmEvent};
use fireside_core::files::{FileCommand, FileEvent, OutgoingFile, Post, Source, new_id};
use fireside_core::voice_message::{End, MAX_BYTES, MEDIA_TYPE, Player, Recorder, VoiceMessage, claimed_ms, file_name};
use fireside_core::{Command, CoreHandle, Event, ServerEvent, invite, store};
use fireside_proto::{ChannelId, ChannelKind, ClientMsg, ServerMsg, VOICE_CHAT_SINCE};

const TIMEOUT: Duration = Duration::from_secs(20);
/// 20 ms at 48 kHz.
const FRAME: usize = 960;

struct Client {
    core: CoreHandle,
    rx: mpsc::Receiver<Event>,
    uid: String,
    invite: invite::Invite,
    text: ChannelId,
    /// One whose chat takes messages.
    voice: Option<ChannelId>,
}

impl Client {
    fn start(name: &str, dir: &Path, invite: &invite::Invite) -> anyhow::Result<Self> {
        let paths = store::Paths { dir: dir.to_path_buf() };
        let mut identity = store::load_or_create_identity(&paths.identity())?;
        identity.nickname = name.to_owned();
        identity.save(&paths.identity())?;
        let uid = identity.uid().to_string();
        let (tx, rx) = mpsc::channel();
        let config = fireside_core::CoreConfig {
            identity,
            paths,
            auto_update_check: false,
            self_mute: true,
            self_deaf: false,
            audio: Default::default(),
        };
        let core = fireside_core::start(config, move |e| drop(tx.send(e)));
        Ok(Self { core, rx, uid, invite: invite.clone(), text: 0, voice: None })
    }

    fn connect(&mut self) -> anyhow::Result<()> {
        self.core.send(Command::Connect {
            server: 1,
            address: self.invite.address.clone(),
            fingerprint: self.invite.fingerprint.clone(),
            privilege_key: None,
        });
        (self.text, self.voice) = self.wait("connecting", |e| match e {
            Event::Server { event: ServerEvent::Connected { channels, version, .. }, .. } => {
                let first = |kind| channels.iter().find(|c| c.kind == kind).map(|c| c.id);
                Some((first(ChannelKind::Text)?, first(ChannelKind::Voice).filter(|_| version >= VOICE_CHAT_SINCE)))
            }
            _ => None,
        })?;
        Ok(())
    }

    fn wait<T>(&self, what: &str, mut pick: impl FnMut(Event) -> Option<T>) -> anyhow::Result<T> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let event = self.rx.recv_timeout(left).with_context(|| format!("timed out: {what}"))?;
            if let Event::Server { event: ServerEvent::Rejected(r), .. } = &event {
                bail!("rejected: {r}");
            }
            if let Some(found) = pick(event) {
                return Ok(found);
            }
        }
    }

    fn sent(&self, job: u64) -> anyhow::Result<()> {
        let outcome = self.wait("sending", |e| match e {
            Event::File(FileEvent::Sent(j)) if j == job => Some(Ok(())),
            Event::File(FileEvent::Failed { job: j, why }) if j == job => Some(Err(why)),
            _ => None,
        })?;
        outcome.map_err(anyhow::Error::msg)
    }

    fn post(&self, job: u64, channel: ChannelId, file: OutgoingFile) -> anyhow::Result<()> {
        let post = Post { channel, body: String::new(), pings: vec![], role_pings: vec![], reply_to: None };
        self.core.send(Command::File(FileCommand::Post { job, server: 1, post, files: vec![file] }));
        self.sent(job)
    }

    /// The next file on a message in `channel`: its name, type and contents.
    fn posted(&self, channel: ChannelId) -> anyhow::Result<(String, String, Arc<[u8]>)> {
        let a = self.wait("the message", |e| match e {
            Event::Server { event: ServerEvent::Message(ServerMsg::Text(m)), .. } if m.channel == channel => {
                m.attachments.into_iter().next()
            }
            _ => None,
        })?;
        let bytes = self.fetch(Source::Channel { server: 1, id: a.id, size: a.size })?;
        Ok((a.name, a.media_type, bytes))
    }

    fn fetch(&self, source: Source) -> anyhow::Result<Arc<[u8]>> {
        let key = source.key();
        self.core.send(Command::File(FileCommand::Fetch(source)));
        let result = self.wait("the file", |e| match e {
            Event::File(FileEvent::Fetched { key: k, result }) if k == key => Some(result),
            _ => None,
        })?;
        result.map_err(anyhow::Error::msg)
    }
}

/// Three seconds of a tone that slides from one pitch to another, so that it's like itself only at
/// the right time.
fn sound(from: f32, to: f32) -> Vec<f32> {
    let len = 3 * 48_000;
    let mut turns = 0.0f32;
    let mut at = |i: usize| {
        turns = (turns + (from + (to - from) * i as f32 / len as f32) / 48_000.0).fract();
        0.4 * (std::f32::consts::TAU * turns).sin()
    };
    (0..len).map(&mut at).collect()
}

fn record(sound: &[f32]) -> anyhow::Result<Vec<u8>> {
    let mut recorder = Recorder::new(1, MAX_BYTES);
    for frame in sound.as_chunks::<FRAME>().0 {
        recorder.push(frame, 1, -10.0);
    }
    recorder.finish().into_file(1).context("a recording")
}

fn outgoing(name: String, bytes: &[u8]) -> anyhow::Result<OutgoingFile> {
    let id = new_id().map_err(anyhow::Error::msg)?;
    Ok(OutgoingFile { id, name, media_type: MEDIA_TYPE.into(), bytes: bytes.into() })
}

/// What's heard when it's played, or why it isn't.
fn play(file: &[u8]) -> anyhow::Result<Vec<f32>> {
    let message = VoiceMessage::parse(file).map_err(anyhow::Error::msg)?;
    let mut player = Player::new(1, Arc::new(message), 0);
    let mut heard = Vec::new();
    loop {
        let mut tick = [0.0; FRAME * 2];
        player.mix(&mut tick, 1.0);
        heard.extend(tick.iter().step_by(2));
        match player.status().1 {
            Some(End::Finished) => return Ok(heard),
            Some(End::Broken) => bail!("broken after {} ms", heard.len() / 48),
            None => {}
        }
    }
}

/// How much of what's heard is the sound that was recorded, from 0 to 1, give or take 8 samples.
fn likeness(sent: &[f32], heard: &[f32]) -> f32 {
    let alike = |shift: usize| {
        let (sent, heard) = (&sent[8..], &heard[shift..]);
        let n = sent.len().min(heard.len());
        let sum = |a: &[f32], b: &[f32]| a[..n].iter().zip(&b[..n]).map(|(a, b)| a * b).sum::<f32>();
        sum(sent, heard) / (sum(sent, sent) * sum(heard, heard)).sqrt()
    };
    (0..=16).map(alike).fold(0.0, f32::max)
}

fn check(sent: &[f32], (name, media_type, bytes): (&str, &str, &[u8])) -> anyhow::Result<()> {
    ensure!((name, media_type) == ("Voice message 0m03s.ogg", "audio/ogg"), "{name}, {media_type}");
    ensure!(claimed_ms(name) == Some(3_000));
    let message = VoiceMessage::parse(bytes).map_err(anyhow::Error::msg)?;
    ensure!(message.waveform.is_some() && message.ms().abs_diff(3_000) < 25, "{} ms", message.ms());
    let alike = likeness(sent, &play(bytes)?);
    ensure!(alike > 0.98, "only {alike} of it is what was recorded");
    println!("{} bytes, {} ms, {alike:.4} the same", bytes.len(), message.ms());
    Ok(())
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path());
    entries.flat_map(|p| if p.is_dir() { walk(&p) } else { vec![p] }).collect()
}

/// Which of `secrets` are in a file under `dir`.
fn found(dir: &Path, secrets: &[&[u8]]) -> Vec<String> {
    let files: Vec<Vec<u8>> = walk(dir).iter().map(|path| std::fs::read(path).unwrap_or_default()).collect();
    let there = |secret: &&&[u8]| files.iter().any(|bytes| bytes.windows(secret.len()).any(|w| w == **secret));
    secrets.iter().filter(there).map(|secret| secret.escape_ascii().to_string()).collect()
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [link, scratch, data] = args.as_slice() else {
        bail!("usage: voice_messages_e2e <invite link> <scratch dir> <server data dir>")
    };
    let (scratch, data) = (Path::new(scratch), Path::new(data));
    let invite = invite::parse(link).map_err(anyhow::Error::msg)?;
    let mut alice = Client::start("alice", &scratch.join("alice"), &invite)?;
    let mut bob = Client::start("bob", &scratch.join("bob"), &invite)?;
    bob.connect()?;
    alice.connect()?;
    let stored = || walk(&data.join("attachments")).len();
    ensure!(stored() == 0, "start with an empty server");

    // 1. Recorded and listened to. (The parts of the file that would give it away, for later.)
    let private = sound(200.0, 3000.0);
    let file = record(&private)?;
    let heard = play(&file)?;
    let (alike, other) = (likeness(&private, &heard), likeness(&sound(3000.0, 200.0), &heard));
    ensure!(alike > 0.98 && other < 0.1, "{alike} the same, and {other} the same as another");
    let middle = file.len() / 2;
    let secrets: [&[u8]; 5] =
        [b"Voice message", b"0m03s", b"OpusTags", b"FIRESIDE_WAVEFORM", &file[middle..middle + 24]];
    std::thread::sleep(Duration::from_millis(500));
    ensure!(stored() == 0 && found(data, &secrets).is_empty(), "something got there before it was sent");
    println!("PASS 1: nothing leaves before it's sent");

    // 2. Sent privately, while Bob's away.
    alice.core.send(Command::Dm(DmCommand::Open { server: 1, uid: bob.uid.clone() }));
    alice.wait("the conversation", |e| matches!(e, Event::Dm(DmEvent::Opened(_))).then_some(()))?;
    bob.core.send(Command::Disconnect { server: 1 });
    bob.wait("disconnecting", |e| {
        matches!(e, Event::Server { event: ServerEvent::Disconnected { .. }, .. }).then_some(())
    })?;
    let files = vec![outgoing(file_name(3_000), &file)?];
    let (peer, body) = (bob.uid.clone(), String::new());
    alice.core.send(Command::File(FileCommand::Dm { job: 1, peer, body, reply: None, files }));
    alice.sent(1)?;
    let last = |e: Event, done: fn(&Conversation) -> bool| match e {
        Event::Dm(DmEvent::Conversation(c)) if done(&c) => c.messages.last()?.attachments.first().cloned(),
        _ => None,
    };
    alice.wait("the server storing it", |e| last(e, |c| c.messages.last().is_some_and(|m| !m.queued())))?;
    ensure!(stored() == 1);
    let there = found(data, &secrets);
    ensure!(there.is_empty(), "the server has {there:?}");
    bob.connect()?;
    let got = bob.wait("the direct message", |e| last(e, |_| true))?;
    let bytes = bob.fetch(Source::Dm { peer: alice.uid.clone(), file: got.clone() })?;
    ensure!(bytes[..] == file[..], "it came back different");
    check(&private, (&got.name, &got.media_type, &bytes))?;
    println!("PASS 2: a private voice message, unreadable on the server");

    // 3. In a channel, where the server does have it: the search above would have found it.
    let public = sound(3000.0, 200.0);
    let file = record(&public)?;
    alice.post(2, alice.text, outgoing(file_name(3_000), &file)?)?;
    let (name, media_type, bytes) = bob.posted(bob.text)?;
    check(&public, (&name, &media_type, &bytes))?;
    ensure!(found(data, &secrets[2..4]).len() == 2, "the search for private ones finds nothing at all");
    println!("PASS 3: a voice message in a channel");

    // 4. Beside a call. Bob isn't in it.
    if let Some(lounge) = alice.voice {
        alice.core.send(Command::Send { server: 1, msg: ClientMsg::JoinVoice { channel: lounge } });
        alice.wait("joining the call", |e| match e {
            Event::Server { event: ServerEvent::Message(ServerMsg::UserUpdated(u)), .. } => {
                (u.uid == alice.uid && u.voice_channel == Some(lounge)).then_some(())
            }
            _ => None,
        })?;
        let said = sound(500.0, 2000.0);
        alice.post(3, lounge, outgoing(file_name(3_000), &record(&said)?)?)?;
        let (name, media_type, bytes) = bob.posted(lounge)?;
        check(&said, (&name, &media_type, &bytes))?;
        alice.core.send(Command::Send { server: 1, msg: ClientMsg::LeaveVoice });
        println!("PASS 4: a voice message in a voice channel's chat");
    } else {
        println!("SKIP 4: this server has no chats in voice channels");
    }

    // 5. From someone who means harm, or a bad disk.
    let mut changed = file.clone();
    changed[middle] ^= 0x55;
    let bad: [(&str, Vec<u8>); 4] = [
        ("cut short", file[..middle].to_vec()),
        ("changed", changed),
        ("made up", b"OggS".iter().copied().cycle().take(50_000).collect()),
        ("too large", vec![0; MAX_BYTES as usize + 1]),
    ];
    for (job, (what, bytes)) in (4..).zip(bad) {
        alice.post(job, alice.text, outgoing(file_name(3_000), &bytes)?)?;
        let (.., got) = bob.posted(bob.text)?;
        ensure!(got[..] == bytes[..]);
        match play(&got) {
            Ok(heard) => bail!("{what}: it played, {} ms", heard.len() / 48),
            Err(why) => println!("{what}: {why}"),
        }
    }
    println!("PASS 5: damaged ones arrive and don't play");
    println!("ALL PASSED");
    Ok(())
}
