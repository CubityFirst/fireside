//! Creating, importing, switching and deleting identities through the core, against a scratch
//! config directory. The last tests sign in to a server of their own, to see what reaches it and
//! what still comes from it.

use std::sync::mpsc;
use std::time::Duration;

use fireside_core::dm::{Change, DmCommand, DmEvent};
use fireside_core::store::{self, Paths};
use fireside_core::{Command, CoreConfig, CoreHandle, Event, Identity, IdentitySummary, ServerEvent};
use fireside_proto::{
    ClientMsg, MessageId, PROTOCOL_VERSION, RejectReason, ServerInfo, ServerMsg, UserProfile, read_frame, write_frame,
};

struct Harness {
    core: CoreHandle,
    events: mpsc::Receiver<Event>,
    paths: Paths,
}

impl Harness {
    fn start(name: &str, identity: Identity) -> Self {
        let dir = std::env::temp_dir().join(format!("fireside-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = Paths { dir };
        identity.save(&paths.identity()).unwrap();
        Self::open(paths, identity)
    }

    /// Starts a core with what's in `paths` already.
    fn open(paths: Paths, identity: Identity) -> Self {
        let (tx, events) = mpsc::channel();
        let config = CoreConfig {
            identity,
            paths: paths.clone(),
            auto_update_check: false,
            self_mute: true,
            self_deaf: true,
            audio: Default::default(),
        };
        let core = fireside_core::start(config, move |event| {
            let _ = tx.send(event);
        });
        Self { core, events, paths }
    }

    /// The first event `pick` accepts, skipping the rest.
    fn wait<T>(&self, mut pick: impl FnMut(Event) -> Option<T>) -> T {
        loop {
            let event = self.events.recv_timeout(Duration::from_secs(10)).expect("timed out waiting for the core");
            if let Some(found) = pick(event) {
                return found;
            }
        }
    }

    fn me(&self) -> IdentitySummary {
        self.wait(|e| match e {
            Event::Identity(me) => Some(me),
            _ => None,
        })
    }

    fn saved(&self) -> Vec<String> {
        self.wait(|e| match e {
            Event::SavedIdentities(list) => Some(list.into_iter().map(|i| i.nickname).collect()),
            _ => None,
        })
    }

    fn added(&self) -> IdentitySummary {
        self.wait(|e| match e {
            Event::IdentityAdded(added) => Some(added),
            Event::Error(e) => panic!("unexpected error: {e}"),
            _ => None,
        })
    }

    /// Makes an identity and switches to it.
    fn added_and_used(&self, nickname: &str) {
        self.core.send(Command::CreateIdentity { nickname: nickname.into() });
        self.core.send(Command::SwitchIdentity { uid: self.added().uid });
        self.wait(|e| matches!(e, Event::IdentitySwitched).then_some(()));
    }

    fn error(&self) -> String {
        self.wait(|e| match e {
            Event::Error(e) => Some(e),
            _ => None,
        })
    }

    fn active_on_disk(&self) -> Identity {
        Identity::load(&self.paths.identity()).unwrap()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.paths.dir);
    }
}

/// In a long conversation, what you send is written beside its file at first, where older versions
/// don't look. Quitting puts it in the file, and so does switching to another identity.
#[test]
fn what_was_sent_is_in_the_conversations_file_after_quitting() {
    let me = Identity::generate("ember").unwrap();
    let friend = Identity::generate("friend").unwrap();
    let mut h = Harness::start("quitting-dms", me.clone());
    let uid = friend.uid();
    let dir = h.paths.dms(me.uid());
    let file = dir.join(format!("{}.toml", hex::encode(uid.as_bytes())));
    let sent = file.with_extension("sent");
    let key = hex::encode(friend.public_key());
    let mut text = format!("uid = \"{uid}\"\npublic_key = \"{key}\"\nnickname = \"friend\"\n");
    for n in 0..20 {
        let body = "x".repeat(4000);
        let id = hex::encode([n; 16]);
        text += &format!("\n[[message]]\nid = \"{id}\"\noutgoing = false\nsent_at = 1\nbody = \"{body}\"\n");
    }
    // Written while another identity is in use, so that it's loaded with the switch back.
    h.added_and_used("other");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(&file, text).unwrap();
    let send = |h: &Harness, body: &str| {
        h.core.send(Command::SwitchIdentity { uid: me.uid().to_string() });
        let (peer, body) = (uid.to_string(), body.to_owned());
        h.core.send(Command::Dm(DmCommand::Send { peer, body, reply: None }));
        h.wait(|e| matches!(e, Event::Dm(DmEvent::Changed { change: Change::Added { .. }, .. })).then_some(()));
        assert!(sent.exists() && !std::fs::read_to_string(&file).unwrap().contains("answer"));
    };
    send(&h, "the first answer");
    h.added_and_used("another");
    assert!(!sent.exists() && std::fs::read_to_string(&file).unwrap().contains("the first answer"));
    std::fs::write(&file, std::fs::read_to_string(&file).unwrap().replace("the first answer", "first")).unwrap();
    send(&h, "the second answer");
    // Its only handle.
    std::mem::replace(&mut h.core, CoreHandle::detached().0).finish();
    assert!(!sent.exists() && std::fs::read_to_string(&file).unwrap().contains("the second answer"));
}

#[test]
fn create_import_switch_and_delete() {
    let alpha = Identity::generate("alpha").unwrap();
    let h = Harness::start("identities", alpha.clone());
    assert!(h.saved().is_empty());

    h.core.send(Command::CreateIdentity { nickname: "beta".into() });
    let beta = h.added();
    assert_eq!(h.saved(), ["beta"]);

    // A bare export string has no nickname, so it takes the one given.
    let gamma = Identity::generate("ignored").unwrap();
    h.core.send(Command::ImportIdentity { text: gamma.export_string(), nickname: "gamma".into() });
    assert_eq!(h.added().uid, gamma.uid().to_string());
    assert_eq!(h.saved(), ["beta", "gamma"]);

    h.core.send(Command::ImportIdentity { text: alpha.to_file_string(), nickname: "x".into() });
    assert!(h.error().contains("already using"));
    h.core.send(Command::ImportIdentity { text: gamma.export_string(), nickname: "x".into() });
    assert!(h.error().contains("already saved"));

    // Switching makes beta the file other tools read, and keeps alpha saved.
    h.core.send(Command::SwitchIdentity { uid: beta.uid.clone() });
    assert_eq!(h.me().uid, beta.uid);
    assert_eq!(h.saved(), ["alpha", "gamma"]);
    h.wait(|e| matches!(e, Event::IdentitySwitched).then_some(()));
    assert_eq!(h.active_on_disk().uid().to_string(), beta.uid);
    let kept = store::list_saved_identities(&h.paths, h.active_on_disk().uid());
    assert!(kept.iter().any(|s| s.identity.uid() == alpha.uid() && s.identity.counter() == alpha.counter()));

    h.core.send(Command::DeleteIdentity { uid: beta.uid.clone() });
    assert!(h.error().contains("the one you're using"));
    h.core.send(Command::DeleteIdentity { uid: gamma.uid().to_string() });
    h.wait(|e| matches!(e, Event::IdentityDeleted(uid) if uid == gamma.uid().to_string()).then_some(()));
    assert_eq!(h.saved(), ["alpha"]);

    h.core.send(Command::SwitchIdentity { uid: alpha.uid().to_string() });
    h.wait(|e| matches!(e, Event::IdentitySwitched).then_some(()));
    assert_eq!(h.active_on_disk().uid(), alpha.uid());
    let saved = store::list_saved_identities(&h.paths, alpha.uid());
    assert_eq!(saved.iter().map(|s| s.identity.nickname.as_str()).collect::<Vec<_>>(), ["beta"]);

    // A copy of the active one at a higher level raises it.
    let mut raised = alpha.clone();
    raised.improve_to(alpha.security_level() + 1);
    h.core.send(Command::ImportIdentity { text: raised.export_string(), nickname: "x".into() });
    let level = h.wait(|e| match e {
        Event::IdentityRaised(level) => Some(level),
        _ => None,
    });
    assert_eq!(level, raised.security_level());
    assert_eq!(h.active_on_disk().counter(), raised.counter());
}

#[test]
fn what_cant_be_saved_is_said_and_doesnt_happen() {
    let alpha = Identity::generate("alpha").unwrap();
    let mut h = Harness::start("unsaved", alpha.clone());
    assert!(h.saved().is_empty());
    h.core.send(Command::CreateIdentity { nickname: "beta".into() });
    let beta = h.added();

    // A folder where identity.toml would be written first.
    let blocked = h.paths.dir.join("identity.tmp");
    std::fs::create_dir(&blocked).unwrap();
    h.core.send(Command::SetNickname("gamma".into()));
    assert_eq!(h.me().nickname, "alpha");
    assert!(h.error().contains("Couldn't save your nickname"));
    h.core.send(Command::SwitchIdentity { uid: beta.uid });
    assert!(h.error().contains("Couldn't switch identities"));
    std::fs::remove_dir(&blocked).unwrap();
    // The switch got as far as saving a copy of alpha, which an older version would go back to.
    assert_eq!(std::fs::read_dir(h.paths.saved()).unwrap().count(), 1, "only beta");

    let details = UserProfile { bio: "Still here".into(), ..Default::default() };
    h.core.send(Command::SetProfileDetails(details.clone()));
    assert_eq!(h.me().profile, details);
    finish(&mut h);
    let again = Harness::open(h.paths.clone(), h.active_on_disk());
    let me = again.me();
    assert_eq!((me.uid, me.profile), (alpha.uid().to_string(), details));
    assert_eq!(again.saved(), ["beta"]);
}

#[test]
fn a_profile_that_cant_be_read_isnt_replaced() {
    let alpha = Identity::generate("alpha").unwrap();
    let mut h = Harness::start("unread-profile", alpha.clone());
    let details = UserProfile { bio: "Water, mostly.".into(), ..Default::default() };
    let mut picture = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff".to_vec();
    picture.extend(b"\x2c\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02\x44\x01\x00\x3b");
    let avatar = Some(fireside_proto::image::hash(&picture));
    h.core.send(Command::SetAvatar(Some(picture)));
    h.core.send(Command::SetProfileDetails(details.clone()));
    h.wait(|e| matches!(e, Event::Identity(me) if me.profile == details).then_some(()));
    finish(&mut h);

    // Out of reach, with something in its place that can't be read as a file.
    let (path, away) = (h.paths.profile(), h.paths.dir.join("away"));
    std::fs::rename(&path, &away).unwrap();
    std::fs::create_dir(&path).unwrap();
    let again = Harness::open(h.paths.clone(), alpha);
    assert!(again.error().contains("Couldn't load your profile"));
    assert_eq!(again.me().profile, UserProfile::default());
    again.core.send(Command::SetAvatar(None));
    assert!(again.error().contains("Couldn't save your picture"));
    // Once it can be read, what's in it is shown instead of being replaced by what was typed
    // without seeing it.
    std::fs::remove_dir(&path).unwrap();
    std::fs::rename(&away, &path).unwrap();
    let typed = UserProfile { bio: "Fire".into(), ..Default::default() };
    again.core.send(Command::SetProfileDetails(typed.clone()));
    again.wait(|e| matches!(e, Event::ImageReady { hash, .. } if Some(hash) == avatar).then_some(()));
    let read = again.wait(|e| match e {
        Event::ProfileRead { avatar, profile } => Some((avatar, profile)),
        _ => None,
    });
    assert_eq!(read, (avatar, details.clone()));
    let me = again.me();
    assert_eq!((me.avatar, me.profile), (avatar, details));
    assert!(again.error().contains("only be read just now"));
    again.core.send(Command::SetProfileDetails(typed.clone()));
    let me = again.me();
    assert_eq!((me.avatar, me.profile), (avatar, typed));
}

/// What one connection sent before it ended.
struct Session {
    public_key: [u8; 32],
    /// The newest message of each report of what's been read.
    read: Vec<MessageId>,
}

/// A read report that makes the server below stop reading, and talk instead.
const STALL: MessageId = -1;

/// Short bursts of (silent) voice from session 2, until the connection ends.
async fn talk(conn: quinn::Connection) {
    for seq in 0u16.. {
        let mut packet = 2u32.to_le_bytes().to_vec();
        let opus: &[u8] = if seq % 2 == 0 { &[0xF8, 0xFF, 0xFE] } else { &[] };
        packet.extend(fireside_proto::voice::encode_outgoing(seq, opus));
        if conn.send_datagram(packet.into()).is_err() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A server that welcomes everyone, and tells what each connection sent once it has ended. Someone
/// whose name starts with "slow" waits a second for it, and "refused" at the end is.
fn listen(runtime: &tokio::runtime::Runtime) -> (String, mpsc::Receiver<Session>) {
    let cert = rcgen::generate_simple_self_signed(vec![fireside_proto::TLS_SERVER_NAME.to_owned()]).unwrap();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
    #[allow(deprecated)]
    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.cert.der().clone()], key.into())
        .unwrap();
    tls.alpn_protocols = vec![fireside_proto::ALPN.to_vec()];
    let tls = quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap();
    let mut config = quinn::ServerConfig::with_crypto(std::sync::Arc::new(tls));
    // Shorter than the wait for a session, so one that's cut off still tells what arrived.
    let mut transport = quinn::TransportConfig::default();
    transport.max_idle_timeout(Some(Duration::from_secs(4).try_into().unwrap()));
    config.transport_config(std::sync::Arc::new(transport));
    let _runtime = runtime.enter();
    let endpoint = quinn::Endpoint::server(config, "127.0.0.1:0".parse().unwrap()).unwrap();
    let address = endpoint.local_addr().unwrap().to_string();
    let (tx, sessions) = mpsc::channel();
    runtime.spawn(async move {
        while let Some(incoming) = endpoint.accept().await {
            let tx = tx.clone();
            tokio::spawn(async move {
                let conn = incoming.await.unwrap();
                let (mut send, mut recv) = conn.accept_bi().await.unwrap();
                let Ok(ClientMsg::Hello { public_key, nickname, .. }) = read_frame(&mut recv).await else {
                    panic!("no hello")
                };
                if nickname.starts_with("slow") {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                if nickname.ends_with("refused") {
                    let refusal = ServerMsg::Rejected(RejectReason::Banned { reason: "spam".into() });
                    let _ = write_frame(&mut send, &refusal).await;
                    conn.closed().await;
                    return;
                }
                let info = ServerInfo {
                    name: "Test".into(),
                    motd: String::new(),
                    min_security_level: 0,
                    icon: None,
                    emoji: Vec::new(),
                    direct_messages: false,
                    sounds: Vec::new(),
                    attachments: None,
                };
                let welcome = ServerMsg::Welcome {
                    version: PROTOCOL_VERSION,
                    session: 1,
                    server: info,
                    roles: Vec::new(),
                    channels: Vec::new(),
                    users: Vec::new(),
                    categories: Vec::new(),
                };
                let _ = write_frame(&mut send, &welcome).await;
                let mut read = Vec::new();
                while let Ok(msg) = read_frame::<_, ClientMsg>(&mut recv).await {
                    if let ClientMsg::MarkRead { channels } = msg {
                        read.push(channels[0].1);
                        if channels[0].1 == STALL {
                            talk(conn.clone()).await;
                        }
                    }
                }
                let _ = tx.send(Session { public_key, read });
            });
        }
    });
    (address, sessions)
}

/// Connects `h` to `address` as server 1.
fn connect(h: &Harness, address: &str) {
    h.core.send(Command::Connect { server: 1, address: address.into(), fingerprint: None, privilege_key: None });
    h.wait(|e| matches!(e, Event::Server { event: ServerEvent::Connected { .. }, .. }).then_some(()));
}

/// Reports `message` as read in a lot of channels.
fn mark(h: &Harness, message: MessageId) {
    let channels = (1..=500).map(|channel| (channel, message)).collect();
    h.core.send(Command::Send { server: 1, msg: ClientMsg::MarkRead { channels } });
}

/// Ends the core as the app does, and returns how long that took.
fn finish(h: &mut Harness) -> Duration {
    let core = std::mem::replace(&mut h.core, CoreHandle::detached().0);
    let started = std::time::Instant::now();
    core.finish();
    started.elapsed()
}

#[test]
fn what_was_sent_before_quitting_arrives() {
    const REPORTS: MessageId = 200;
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (address, sessions) = listen(&runtime);
    let mut h = Harness::start("quit", Identity::generate("alpha").unwrap());
    connect(&h, &address);
    (1..=REPORTS).for_each(|message| mark(&h, message));
    finish(&mut h);
    let session = sessions.recv_timeout(Duration::from_secs(10)).expect("the connection ends");
    assert!(session.read.iter().copied().eq(1..=REPORTS), "{} of {REPORTS} arrived", session.read.len());
}

#[test]
fn quitting_isnt_held_up() {
    // Nobody to tell.
    let mut h = Harness::start("quit-offline", Identity::generate("alpha").unwrap());
    let nobody = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = nobody.local_addr().unwrap().to_string();
    h.core.send(Command::Connect { server: 1, address, fingerprint: None, privilege_key: None });
    h.wait(|e| matches!(e, Event::Server { event: ServerEvent::Connecting, .. }).then_some(()));
    let took = finish(&mut h);
    assert!(took < Duration::from_millis(500), "{took:?} while connecting");

    // A server that has stopped listening.
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (address, _sessions) = listen(&runtime);
    let mut h = Harness::start("quit-stuck", Identity::generate("alpha").unwrap());
    connect(&h, &address);
    mark(&h, STALL);
    (1..=2_000).for_each(|message| mark(&h, message));
    let took = finish(&mut h);
    assert!(took < Duration::from_millis(1_600), "{took:?} with a server that doesn't answer");
}

#[test]
fn a_connection_that_was_cut_off_says_no_more() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (address, _sessions) = listen(&runtime);
    let h = Harness::start("cut-off", Identity::generate("alpha").unwrap());
    connect(&h, &address);
    let speaking =
        |e| matches!(e, Event::Server { event: ServerEvent::Speaking { speaking: true, .. }, .. }).then_some(());
    mark(&h, STALL);
    h.wait(speaking);
    // More than the server lets through without reading, so it's still being sent when the
    // connection has to be cut off.
    (1..=2_000).for_each(|message| mark(&h, message));
    h.core.send(Command::Disconnect { server: 1 });
    std::thread::sleep(Duration::from_millis(2_500));
    while h.events.try_recv().is_ok() {}
    std::thread::sleep(Duration::from_millis(500));
    let late = std::iter::from_fn(|| h.events.try_recv().ok()).filter_map(speaking).count();
    assert_eq!(late, 0, "heard from a connection that's gone");
}

#[test]
fn what_was_sent_before_a_switch_arrives_as_the_old_identity() {
    /// Far more than fits on the wire at once, so it's still on its way when the switch comes.
    const REPORTS: MessageId = 200;
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (address, sessions) = listen(&runtime);
    let alpha = Identity::generate("alpha").unwrap();
    let h = Harness::start("switch-order", alpha.clone());
    h.core.send(Command::CreateIdentity { nickname: "beta".into() });
    let beta = h.added();
    connect(&h, &address);
    (1..=REPORTS).for_each(|message| mark(&h, message));
    h.core.send(Command::SwitchIdentity { uid: beta.uid.clone() });
    // Too late: there's no connection for it to go out on, and the next one mustn't get it.
    mark(&h, REPORTS + 1);
    h.wait(|e| matches!(e, Event::IdentitySwitched).then_some(()));
    let old = sessions.recv_timeout(Duration::from_secs(10)).expect("the old connection ends");
    assert_eq!(old.public_key, alpha.public_key());
    assert!(old.read.iter().copied().eq(1..=REPORTS), "{} of {REPORTS} arrived", old.read.len());

    connect(&h, &address);
    h.core.send(Command::Disconnect { server: 1 });
    let new = sessions.recv_timeout(Duration::from_secs(10)).expect("the new connection ends");
    assert_eq!(h.active_on_disk().public_key(), new.public_key);
    assert_eq!((h.active_on_disk().uid().to_string(), new.read), (beta.uid, Vec::new()));
}

#[test]
fn an_answer_that_comes_after_a_switch_isnt_the_new_identitys() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (address, _sessions) = listen(&runtime);
    let start = |name: &str| {
        let h = Harness::start(&name.replace(' ', "-"), Identity::generate(name).unwrap());
        h.core.send(Command::CreateIdentity { nickname: "beta".into() });
        let beta = h.added();
        let address = address.clone();
        h.core.send(Command::Connect { server: 1, address, fingerprint: None, privilege_key: None });
        (h, beta)
    };
    let late = ["slow", "slow refused"].map(start);
    let (refused, _) = start("refused");
    // Being refused on a first connection is reported, and that it ended.
    let events = |e| match e {
        Event::Server { event: ServerEvent::FingerprintLearned(_) | ServerEvent::Connecting, .. } => None,
        Event::Server { event, .. } => Some(event),
        _ => None,
    };
    assert!(matches!(refused.wait(events), ServerEvent::Rejected(RejectReason::Banned { .. })));
    assert!(matches!(refused.wait(events), ServerEvent::Disconnected { reason } if reason.contains("spam")));

    // By now the others have asked to be let in.
    std::thread::sleep(Duration::from_millis(400));
    for (h, beta) in &late {
        h.core.send(Command::SwitchIdentity { uid: beta.uid.clone() });
        h.wait(|e| matches!(e, Event::IdentitySwitched).then_some(()));
    }
    std::thread::sleep(Duration::from_millis(1_500));
    for (h, _) in &late {
        let heard: Vec<ServerEvent> = std::iter::from_fn(|| h.events.try_recv().ok()).filter_map(events).collect();
        assert!(heard.is_empty(), "{heard:?}");
    }
}
