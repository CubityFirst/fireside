//! End-to-end test of files on messages against a running server, with two identities.
//!
//! ```text
//! cargo run -p fireside-core --example files_e2e -- "fireside://localhost:7799?fp=..." \
//!     <scratch dir> <the server's data dir>
//! ```
//!
//! Uses `<scratch dir>/alice` and `<scratch dir>/bob` as the clients' data directories, sends
//! made-up files only, and checks, in order:
//!
//! 1. **channel:** Alice posts a message with two files; Bob gets it and fetches them, byte for
//!    byte. An id nobody posted isn't answered.
//! 2. **deletion:** Alice deletes the message; Bob can't fetch its files any more, and they leave
//!    the server's disk.
//! 3. **direct message:** Alice sends Bob a file while he's offline. Neither its contents nor its
//!    name are anywhere in the server's data directory, and Bob opens it once he's back.
//! 4. **limit:** a file over the server's limit is refused, and nothing is posted.
//! 5. **refusal:** files whose message the server refuses leave its disk when it's given up on.
//! 6. **starting again:** a download stopped and started again, over and over, comes whole.
//! 7. **stopping:** a channel and a direct message stopped with all their files there, right before
//!    they'd go out, don't, and their files leave the disk. Stopped right after, they keep them.
//! 8. **previews:** a picture's preview comes with it in a channel and goes when it's deleted, and
//!    six come with a direct message. A server from before previews takes the messages all the same:
//!    none in the channel, and as many as fit in ten files in the direct one.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use fireside_core::dm::{Conversation, DmCommand, DmEvent};
use fireside_core::files::{FileCommand, FileEvent, OutgoingFile, Post, Preview, Source, new_id};
use fireside_core::{Command, CoreHandle, Event, ServerEvent, invite};
use fireside_proto::attachment::PREVIEWS_SINCE;
use fireside_proto::dm::DmAttachment;
use fireside_proto::{ChannelId, ChannelKind, ClientMsg, ServerMsg, TextMessage};

mod support;

const TIMEOUT: Duration = Duration::from_secs(20);
/// In the file sent privately, and its name: neither may be on the server's disk.
const SECRET: &[u8] = b"the plaintext of a private file";
const SECRET_NAME: &str = "surprise-party-plan.txt";

/// When to stop a job: right before its message goes out, or right after.
#[derive(Clone, Copy, PartialEq)]
enum Stop {
    Before,
    After,
}

type StopAt = Arc<Mutex<Option<(u64, Stop, CoreHandle)>>>;

struct Client {
    name: &'static str,
    stop_at: StopAt,
    /// Jobs the core said it stopped.
    stopped: RefCell<Vec<u64>>,
    core: CoreHandle,
    rx: mpsc::Receiver<Event>,
    uid: String,
    invite: invite::Invite,
    text: ChannelId,
    max_bytes: u64,
    version: u32,
}

impl Client {
    fn start(name: &'static str, dir: &Path, invite: &invite::Invite) -> anyhow::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let (config, uid) = support::config(name, dir)?;
        let stop_at = StopAt::default();
        let (stopping, (answered, answer)) = (stop_at.clone(), mpsc::channel());
        let answer = Mutex::new(answer);
        let whole = Mutex::new(support::Whole::default());
        // Events come from the very task that sends the message, so it's held here meanwhile.
        let core = fireside_core::start(config, move |e| {
            let due = stopping.lock().unwrap().take_if(|(job, when, _)| match &e {
                Event::File(FileEvent::Sending { job: j, sent, total }) => {
                    *when == Stop::Before && j == job && sent == total
                }
                Event::File(FileEvent::Sent(j)) => *when == Stop::After && j == job,
                _ => false,
            });
            if let Some((job, when, core)) = due {
                core.send(Command::File(FileCommand::Stop(job)));
                if when == Stop::Before {
                    let _ = answer.lock().unwrap().recv_timeout(TIMEOUT);
                }
            }
            if matches!(e, Event::File(FileEvent::Stopped(_))) {
                let _ = answered.send(());
            }
            let _ = tx.send(whole.lock().unwrap().of(e));
        });
        Ok(Self {
            name,
            stop_at,
            stopped: RefCell::default(),
            core,
            rx,
            uid,
            invite: invite.clone(),
            text: 0,
            max_bytes: 0,
            version: 0,
        })
    }

    fn connect(&mut self) -> anyhow::Result<()> {
        self.core.send(Command::Connect {
            server: 1,
            address: self.invite.address.clone(),
            fingerprint: self.invite.fingerprint.clone(),
            privilege_key: None,
        });
        let (text, max, version) = self.wait("connected", |e| match e {
            Event::Server { event: ServerEvent::Connected { version, channels, info, .. }, .. } => {
                let text = channels.iter().find(|c| c.kind == ChannelKind::Text)?.id;
                Some((text, info.attachments?.max_bytes, version))
            }
            _ => None,
        })?;
        (self.text, self.max_bytes, self.version) = (text, max, version);
        Ok(())
    }

    fn wait<T>(&self, what: &str, mut pick: impl FnMut(Event) -> Option<T>) -> anyhow::Result<T> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let event = self.rx.recv_timeout(left).with_context(|| format!("[{}] timed out: {what}", self.name))?;
            if let Event::Server { event: ServerEvent::Rejected(r), .. } = &event {
                bail!("[{}] rejected: {r}", self.name);
            }
            match event {
                Event::File(FileEvent::Stopped(job)) => self.stopped.borrow_mut().push(job),
                // A message can't be back in its box and sent too.
                Event::File(FileEvent::Sent(job)) if self.stopped.borrow().contains(&job) => {
                    bail!("[{}] job {job} was sent after it was stopped", self.name);
                }
                _ => {}
            }
            if let Some(found) = pick(event) {
                println!("[{}] ok: {what}", self.name);
                return Ok(found);
            }
        }
    }

    fn file(&self, command: FileCommand) {
        self.core.send(Command::File(command));
    }

    fn post(&self, job: u64, body: &str, files: Vec<OutgoingFile>) {
        let post = Post { channel: self.text, body: body.into(), pings: vec![], role_pings: vec![], reply_to: None };
        self.file(FileCommand::Post { job, server: 1, post, files });
    }

    fn message(&self, body: &str) -> anyhow::Result<TextMessage> {
        self.wait("the message arrives", |e| match e {
            Event::Server { event: ServerEvent::Message(ServerMsg::Text(m)), .. } if m.body == body => Some(m),
            _ => None,
        })
    }

    fn fetch(&self, source: Source) -> anyhow::Result<Result<Arc<[u8]>, String>> {
        let key = source.key();
        self.file(FileCommand::Fetch(source));
        self.wait("a fetch is answered", |e| match e {
            Event::File(FileEvent::Fetched { key: k, result }) if k == key => Some(result),
            _ => None,
        })
    }

    /// How sending `job` ended.
    fn outcome(&self, job: u64) -> anyhow::Result<Result<(), String>> {
        self.wait("sending ends", |e| match e {
            Event::File(FileEvent::Sent(j)) if j == job => Some(Ok(())),
            Event::File(FileEvent::Failed { job: j, why }) if j == job => Some(Err(why)),
            Event::File(FileEvent::Stopped(j)) if j == job => Some(Err("stopped".into())),
            _ => None,
        })
    }
}

fn outgoing(name: &str, bytes: Vec<u8>) -> anyhow::Result<OutgoingFile> {
    let id = new_id().map_err(anyhow::Error::msg)?;
    Ok(OutgoingFile {
        id,
        name: name.into(),
        media_type: "application/octet-stream".into(),
        bytes: bytes.into(),
        preview: None,
    })
}

/// One of `len` bytes with a preview of `small`.
fn with_preview(len: usize, small: Vec<u8>) -> anyhow::Result<OutgoingFile> {
    let (maker, preview) = Preview::new();
    maker.made(small.into());
    Ok(OutgoingFile { preview: Some(preview), ..outgoing("photo.jpg", made_up(len))? })
}

fn made_up(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 31 + i / 977) as u8).collect()
}

/// Every file under `dir`.
fn walk(dir: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path());
    entries.flat_map(|p| if p.is_dir() { walk(&p) } else { vec![p] }).collect()
}

fn stored(data: &Path) -> usize {
    walk(&data.join("attachments")).len()
}

/// Waits until no more than `count` files are stored.
fn drops_to(data: &Path, count: usize) -> anyhow::Result<()> {
    let deadline = Instant::now() + TIMEOUT;
    while stored(data) > count {
        ensure!(Instant::now() < deadline, "still on disk: {:?}", walk(&data.join("attachments")));
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()))
        .init();
    let usage = "usage: files_e2e <invite link> <scratch dir> <server data dir>";
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [link, scratch, data] = args.as_slice() else { bail!(usage) };
    let (scratch, data) = (Path::new(scratch), Path::new(data));
    let invite = invite::parse(link).map_err(anyhow::Error::msg)?;
    let mut alice = Client::start("alice", &scratch.join("alice"), &invite)?;
    let mut bob = Client::start("bob", &scratch.join("bob"), &invite)?;
    bob.connect()?;
    alice.connect()?;
    ensure!(stored(data) == 0, "start with an empty server");

    // 1. A channel message with files.
    let (big, small) = (made_up(3_000_001), made_up(0));
    let started = Instant::now();
    alice.post(1, "with files", vec![outgoing("big.bin", big.clone())?, outgoing("empty.txt", small.clone())?]);
    alice.outcome(1)?.map_err(anyhow::Error::msg)?;
    println!("3 MB up in {:?}", started.elapsed());
    let m = bob.message("with files")?;
    ensure!(m.attachments.iter().map(|a| a.name.as_str()).eq(["big.bin", "empty.txt"]), "{:?}", m.attachments);
    let started = Instant::now();
    for (a, want) in m.attachments.iter().zip([&big, &small]) {
        let got = bob.fetch(Source::Channel { server: 1, id: a.id, size: a.size })?.map_err(anyhow::Error::msg)?;
        ensure!(got[..] == want[..], "{} came back different", a.name);
    }
    println!("and down in {:?}", started.elapsed());
    let unknown = new_id().map_err(anyhow::Error::msg)?;
    ensure!(bob.fetch(Source::Channel { server: 1, id: unknown, size: 5 })?.is_err());
    ensure!(stored(data) == 2, "{} files stored", stored(data));
    println!("PASS 1: files on a channel message");

    // 2. Deleting it.
    alice.core.send(Command::Send { server: 1, msg: ClientMsg::DeleteMessage { channel: m.channel, message: m.id } });
    bob.wait("the message is deleted", |e| match e {
        Event::Server { event: ServerEvent::Message(ServerMsg::MessageDeleted { message, .. }), .. } => {
            (message == m.id).then_some(())
        }
        _ => None,
    })?;
    let a = &m.attachments[0];
    ensure!(bob.fetch(Source::Channel { server: 1, id: a.id, size: a.size })?.is_err(), "still served");
    drops_to(data, 0)?;
    println!("PASS 2: deleted files are gone, from disk too");

    // 3. A direct message with a file, while Bob's away.
    alice.core.send(Command::Dm(DmCommand::Open { server: 1, uid: bob.uid.clone() }));
    alice.wait("conversation opened", |e| matches!(e, Event::Dm(DmEvent::Opened(_))).then_some(()))?;
    bob.core.send(Command::Disconnect { server: 1 });
    bob.wait("disconnected", |e| {
        matches!(e, Event::Server { event: ServerEvent::Disconnected { .. }, .. }).then_some(())
    })?;
    let mut private = SECRET.to_vec();
    private.extend(made_up(200_000));
    let file = outgoing(SECRET_NAME, private.clone())?;
    let (peer, body) = (bob.uid.clone(), "for your eyes only".to_owned());
    alice.file(FileCommand::Dm { job: 2, peer, body, reply: None, files: vec![file] });
    alice.outcome(2)?.map_err(anyhow::Error::msg)?;
    let conversation = |e: Event, done: fn(&Conversation) -> bool| match e {
        Event::Dm(DmEvent::Conversation(c)) if done(&c) => Some(*c),
        _ => None,
    };
    alice.wait("the server stored it", |e| {
        conversation(e, |c| c.messages.last().is_some_and(|m| !m.attachments.is_empty() && !m.queued()))
    })?;
    ensure!(stored(data) == 1);
    for path in walk(data) {
        let bytes = std::fs::read(&path).unwrap_or_default();
        for secret in [SECRET, SECRET_NAME.as_bytes(), b"for your eyes only"] {
            ensure!(!bytes.windows(secret.len()).any(|w| w == secret), "plaintext in {}", path.display());
        }
    }
    bob.connect()?;
    let c = bob.wait("the direct message arrives", |e| {
        conversation(e, |c| c.messages.last().is_some_and(|m| !m.attachments.is_empty()))
    })?;
    let got = c.messages.last().context("a message")?;
    ensure!(got.body == "for your eyes only" && got.attachments[0].name == SECRET_NAME, "{:?}", got.body);
    let source = Source::Dm { peer: alice.uid.clone(), file: got.attachments[0].clone() };
    let opened = bob.fetch(source)?.map_err(anyhow::Error::msg)?;
    ensure!(opened[..] == private[..], "it opened to something else");
    println!("PASS 3: a private file, unreadable on the server");

    // 4. Too big.
    alice.post(3, "too big", vec![outgoing("huge.bin", vec![0; alice.max_bytes as usize + 1])?]);
    let refused = alice.outcome(3)?;
    ensure!(refused.is_err(), "a file over the limit was taken");
    println!("refused with: {}", refused.unwrap_err());
    ensure!(stored(data) == 1);
    println!("PASS 4: the size limit holds");

    // 5. The files get there and the message is refused: they go when it's given up on.
    let long = "x".repeat(fireside_proto::MAX_TEXT_LEN + 1);
    alice.post(4, &long, vec![outgoing("a.bin", made_up(100_000))?, outgoing("b.bin", made_up(9))?]);
    alice.outcome(4)?.map_err(anyhow::Error::msg)?;
    alice.wait("the message is refused", |e| {
        matches!(e, Event::Server { event: ServerEvent::Message(ServerMsg::Error { .. }), .. }).then_some(())
    })?;
    ensure!(stored(data) == 3, "{} files stored", stored(data));
    alice.file(FileCommand::Cancel(4));
    drops_to(data, 1)?;
    println!("PASS 5: a refused message's files are taken back");

    // 6. A download stopped and started again while pieces of it are on their way.
    let file = made_up(3_000_001);
    alice.post(5, "again", vec![outgoing("big.bin", file.clone())?]);
    alice.outcome(5)?.map_err(anyhow::Error::msg)?;
    alice.file(FileCommand::Posted(5));
    let a = bob.message("again")?.attachments[0].clone();
    let source = Source::Channel { server: 1, id: a.id, size: a.size };
    for n in 0..20 {
        bob.file(FileCommand::Fetch(source.clone()));
        std::thread::sleep(Duration::from_millis(n % 5));
        bob.file(FileCommand::CancelFetch(source.key()));
    }
    let got = bob.fetch(source)?.map_err(anyhow::Error::msg)?;
    ensure!(got[..] == file[..], "it came back different");
    println!("PASS 6: a download survives being started again");

    // 7. Stopped at the last moment, and a moment too late.
    let before = stored(data);
    let word = |when| if when == Stop::Before { "stopped" } else { "kept" };
    let dm_body = "a private one";
    for (job, when, private) in
        [(20, Stop::Before, false), (21, Stop::Before, true), (22, Stop::After, false), (23, Stop::After, true)]
    {
        *alice.stop_at.lock().unwrap() = Some((job, when, alice.core.clone()));
        let files = vec![outgoing("a.bin", made_up(5_000))?, outgoing("b.bin", made_up(70_000))?];
        if private {
            let (peer, body) = (bob.uid.clone(), format!("{dm_body}, {}", word(when)));
            alice.file(FileCommand::Dm { job, peer, body, reply: None, files });
        } else {
            alice.post(job, word(when), files);
        }
        let outcome = alice.outcome(job)?;
        if when == Stop::Before {
            ensure!(outcome == Err("stopped".into()), "job {job}: {outcome:?}");
            drops_to(data, before).with_context(|| format!("job {job}"))?;
            continue;
        }
        ensure!(outcome == Ok(()), "job {job}: {outcome:?}");
        let source = bob.wait("only the message that wasn't stopped arrives", |e| match e {
            Event::Server { event: ServerEvent::Message(ServerMsg::Text(m)), .. } if !private => {
                let a = &m.attachments[1];
                Some((m.body == "kept").then_some(Source::Channel { server: 1, id: a.id, size: a.size }))
            }
            Event::Dm(DmEvent::Conversation(c)) if private => {
                let ours: Vec<_> = c.messages.iter().filter(|m| m.body.starts_with(dm_body)).collect();
                let file = ours.last()?.attachments[1].clone();
                Some((ours.len() == 1).then_some(Source::Dm { peer: alice.uid.clone(), file }))
            }
            _ => None,
        })?;
        let source = source.with_context(|| format!("job {job}: a stopped message arrived"))?;
        // The stop has been dealt with once this is answered, and changed nothing.
        let missing = Source::Channel { server: 1, id: unknown, size: 5 };
        alice.file(FileCommand::Fetch(missing));
        alice.wait("the late stop does nothing", |e| match e {
            Event::File(FileEvent::Stopped(_)) => Some(Err(anyhow::anyhow!("job {job} was stopped after it went out"))),
            Event::File(FileEvent::Fetched { .. }) => Some(Ok(())),
            _ => None,
        })??;
        let got = bob.fetch(source)?.map_err(anyhow::Error::msg)?;
        ensure!(got[..] == made_up(70_000)[..], "job {job}: it came back different");
    }
    ensure!(stored(data) == before + 4, "{} files stored", stored(data) - before);
    println!("PASS 7: stopping a message at the last moment stops it, and not after that");

    // 8. Previews.
    let before = stored(data);
    let knows = alice.version >= PREVIEWS_SINCE;
    alice.post(30, "a photo", vec![with_preview(200_000, made_up(70_001))?]);
    alice.outcome(30)?.map_err(anyhow::Error::msg)?;
    alice.file(FileCommand::Posted(30));
    let m = bob.message("a photo")?;
    let a = &m.attachments[0];
    ensure!(a.preview.is_some() == knows, "{a:?} on version {}", alice.version);
    ensure!(stored(data) == before + 1 + usize::from(knows));
    if let Some(p) = a.preview {
        let source = Source::Channel { server: 1, id: p.id, size: p.size };
        let got = bob.fetch(source.clone())?.map_err(anyhow::Error::msg)?;
        ensure!(got[..] == made_up(70_001)[..], "the preview came back different");
        let delete = ClientMsg::DeleteMessage { channel: m.channel, message: m.id };
        alice.core.send(Command::Send { server: 1, msg: delete });
        drops_to(data, before)?;
        ensure!(bob.fetch(source)?.is_err(), "still served");
    }
    let before = stored(data);
    let files = (0..6).map(|n| with_preview(20_000 + n, made_up(900 + n))).collect::<Result<_, _>>()?;
    let (peer, body) = (bob.uid.clone(), "six photos".to_owned());
    alice.file(FileCommand::Dm { job: 31, peer, body, reply: None, files });
    alice.outcome(31)?.map_err(anyhow::Error::msg)?;
    let got = bob.wait("the photos arrive", |e| match e {
        Event::Dm(DmEvent::Conversation(c)) => c.messages.iter().find(|m| m.body == "six photos").cloned(),
        _ => None,
    })?;
    let previews: Vec<_> = got.attachments.iter().map(|a| a.preview.clone()).collect();
    let some = previews.iter().flatten().count();
    ensure!(previews.len() == 6 && some == if knows { 6 } else { 4 }, "{some} of {}", previews.len());
    ensure!(stored(data) == before + 6 + some);
    for (n, (file, preview)) in got.attachments.iter().zip(previews).enumerate() {
        let of = |file| Source::Dm { peer: alice.uid.clone(), file };
        let whole = bob.fetch(of(file.clone()))?.map_err(anyhow::Error::msg)?;
        ensure!(whole[..] == made_up(20_000 + n)[..], "file {n}");
        if let Some(p) = preview {
            let (name, media_type) = Default::default();
            let small = DmAttachment { id: p.id, key: p.key, size: p.size, name, media_type, preview: None };
            let small = bob.fetch(of(small))?.map_err(anyhow::Error::msg)?;
            ensure!(small[..] == made_up(900 + n)[..], "preview {n}");
        }
    }
    println!("PASS 8: previews on version {}: {}", alice.version, if knows { "all" } else { "what it can take" });
    println!("ALL PASSED");
    Ok(())
}
