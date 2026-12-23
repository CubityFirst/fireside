//! Where the core sends files and sound clips: on a stream of their own with a server that has those,
//! and on the control stream with one that doesn't.

use std::sync::{Arc, mpsc};
use std::time::Duration;

use fireside_core::files::{FileCommand, FileEvent, OutgoingFile, Post, Source, new_id};
use fireside_core::store::Paths;
use fireside_core::{Command, CoreConfig, CoreHandle, Event, Identity, ServerEvent};
use fireside_proto::attachment::CHUNK;
use fireside_proto::bulk::{self, Path};
use fireside_proto::{
    AdminAction, AttachmentLimits, ClientMsg, FrameError, PROTOCOL_VERSION, ServerInfo, ServerMsg, read_frame,
    write_frame,
};

/// Whether a message came on the bulk stream, and what it was.
type Heard = (bool, ClientMsg);

fn quic_config() -> quinn::ServerConfig {
    let cert = rcgen::generate_simple_self_signed(vec![fireside_proto::TLS_SERVER_NAME.to_owned()]).unwrap();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.cert.der().clone()], key.into())
        .unwrap();
    tls.alpn_protocols = vec![fireside_proto::ALPN.to_vec()];
    quinn::ServerConfig::with_crypto(Arc::new(quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap()))
}

/// A server on protocol `version` that takes every upload and serves `file` for every fetch, on
/// the bulk stream if it has those. Tells what it hears.
async fn serve(endpoint: quinn::Endpoint, version: u32, file: Arc<[u8]>, heard: mpsc::Sender<Heard>) {
    let conn = endpoint.accept().await.unwrap().await.unwrap();
    let (mut send, mut recv) = conn.accept_bi().await.unwrap();
    let hello: ClientMsg = read_frame(&mut recv).await.unwrap();
    assert!(matches!(hello, ClientMsg::Hello { .. }));
    let server = ServerInfo {
        name: "Test".into(),
        motd: String::new(),
        min_security_level: 0,
        icon: None,
        emoji: Vec::new(),
        direct_messages: false,
        sounds: Vec::new(),
        attachments: Some(AttachmentLimits { max_bytes: 1 << 24 }),
    };
    let (roles, channels, users, categories) = Default::default();
    let welcome = ServerMsg::Welcome { version, session: 1, server, roles, channels, users, categories };
    write_frame(&mut send, &welcome).await.unwrap();

    let (tx, mut msgs) = tokio::sync::mpsc::unbounded_channel::<Heard>();
    let control = tx.clone();
    tokio::spawn(async move {
        while let Ok(msg) = read_frame(&mut recv).await {
            let _ = control.send((false, msg));
        }
    });
    let from = conn.clone();
    tokio::spawn(async move {
        let Ok((reports, data)) = from.accept_bi().await else { return };
        let mut stream = bulk::Receiver::accept(data, reports).await.unwrap().expect("a bulk stream");
        loop {
            match stream.next().await {
                Ok(msg) => drop(tx.send((true, msg))),
                Err(FrameError::Unknown(why)) => panic!("{why}"),
                Err(_) => return,
            }
        }
    });
    let mut answers = None;
    let (mut received, mut size) = (0, 0);
    while let Some((on_bulk, msg)) = msgs.recv().await {
        let _ = heard.send((on_bulk, msg.clone()));
        match msg {
            ClientMsg::StartUpload { id, size: whole, .. } => {
                (received, size) = (0, whole);
                write_frame(&mut send, &ServerMsg::UploadProgress { id, received }).await.unwrap();
            }
            ClientMsg::UploadChunk { id, data } => {
                received += data.len() as u64;
                assert!(received <= size);
                write_frame(&mut send, &ServerMsg::UploadProgress { id, received }).await.unwrap();
            }
            ClientMsg::FetchAttachment { id, offset } => {
                let at = offset as usize;
                let data = file[at..file.len().min(at + CHUNK)].to_vec();
                let answer = ServerMsg::AttachmentChunk { id, offset, total: file.len() as u64, data };
                if version < bulk::SINCE {
                    write_frame(&mut send, &answer).await.unwrap();
                    continue;
                }
                if answers.is_none() {
                    let (data, reports) = conn.open_bi().await.unwrap();
                    let path = || Path { rtt: Duration::from_millis(1), cwnd: 1 << 20 };
                    answers = Some(bulk::Sender::start(data, reports, path).await.unwrap());
                }
                answers.as_mut().unwrap().send(&answer).await.unwrap();
            }
            _ => {}
        }
    }
}

struct Client {
    core: CoreHandle,
    events: mpsc::Receiver<Event>,
    heard: mpsc::Receiver<Heard>,
    dir: std::path::PathBuf,
    runtime: Option<tokio::runtime::Runtime>,
}

impl Client {
    fn connect(version: u32, file: &[u8]) -> Self {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let guard = runtime.enter();
        let endpoint = quinn::Endpoint::server(quic_config(), "127.0.0.1:0".parse().unwrap()).unwrap();
        drop(guard);
        let address = endpoint.local_addr().unwrap().to_string();
        let (tx, heard) = mpsc::channel();
        runtime.spawn(serve(endpoint, version, file.into(), tx));

        let dir = std::env::temp_dir().join(format!("fireside-test-bulk-{version}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = CoreConfig {
            identity: Identity::generate("ash").unwrap(),
            paths: Paths { dir: dir.clone() },
            auto_update_check: false,
            self_mute: true,
            self_deaf: true,
            audio: Default::default(),
        };
        let (tx, events) = mpsc::channel();
        let core = fireside_core::start(config, move |event| drop(tx.send(event)));
        core.send(Command::Connect { server: 1, address, fingerprint: None, privilege_key: None });
        let client = Self { core, events, heard, dir, runtime: Some(runtime) };
        client.wait(|e| matches!(e, Event::Server { event: ServerEvent::Connected { .. }, .. }).then_some(()));
        client
    }

    fn wait<T>(&self, mut pick: impl FnMut(Event) -> Option<T>) -> T {
        loop {
            let event = self.events.recv_timeout(Duration::from_secs(10)).expect("timed out waiting for the core");
            if let Some(found) = pick(event) {
                return found;
            }
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.runtime.take().unwrap().shutdown_background();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn files_go_on_the_bulk_stream_only_if_the_server_has_one() {
    let file: Vec<u8> = (0..CHUNK * 50 + 7).map(|i| (i * 7 + i / 251) as u8).collect();
    for version in [bulk::SINCE - 1, PROTOCOL_VERSION] {
        let client = Client::connect(version, &file);
        let id = new_id().unwrap();
        let source = Source::Channel { server: 1, id, size: file.len() as u64 };
        client.core.send(Command::File(FileCommand::Fetch(source)));
        let fetched = client.wait(|e| match e {
            Event::File(FileEvent::Fetched { result, .. }) => Some(result.unwrap()),
            _ => None,
        });
        assert!(*fetched == file[..], "v{version}: the file came back changed");

        let id = new_id().unwrap();
        let post = Post { channel: 1, body: "look".into(), pings: vec![], role_pings: vec![], reply_to: None };
        let sending = OutgoingFile { id, name: "a.bin".into(), media_type: String::new(), bytes: file[..].into() };
        client.core.send(Command::File(FileCommand::Post { job: 1, server: 1, post, files: vec![sending] }));
        client.wait(|e| matches!(e, Event::File(FileEvent::Sent(1))).then_some(()));
        client.core.send(Command::File(FileCommand::Cancel(1)));
        let clip = AdminAction::AddSound { name: "horn".into(), clip: vec![0; 9] };
        client.core.send(Command::Send { server: 1, msg: ClientMsg::Admin(clip) });

        // Those on different streams come in either order.
        let (mut uploaded, mut posted, mut cancelled, mut added) = (Vec::new(), false, false, false);
        while !(posted && cancelled && added) {
            let (on_bulk, msg) = client.heard.recv_timeout(Duration::from_secs(10)).expect("the server hears it");
            let upload = match msg {
                ClientMsg::StartUpload { .. } => true,
                ClientMsg::UploadChunk { data, .. } => {
                    uploaded.extend(data);
                    true
                }
                ClientMsg::SendText { .. } => {
                    assert!(uploaded == file, "v{version}: posted before the file was there");
                    posted = true;
                    false
                }
                ClientMsg::CancelUpload { .. } => {
                    cancelled = true;
                    true
                }
                ClientMsg::Admin(AdminAction::AddSound { .. }) => {
                    added = true;
                    true
                }
                _ => false,
            };
            assert_eq!(on_bulk, upload && version >= bulk::SINCE, "v{version}");
        }
    }
}
