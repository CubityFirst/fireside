//! End-to-end check of scheduled messages against a running server, with two identities.
//!
//! ```text
//! cargo run -p fireside-core --example scheduled -- "<invite>" <scratch dir>
//! ```
//!
//! Alice schedules a message 3 seconds ahead and another an hour ahead, then disconnects. Bob,
//! still connected, should get the first one about 3 seconds later, posted as Alice's. When Alice
//! connects again, the welcome is followed by her list with only the hour-ahead one left, which
//! she cancels.

use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use fireside_core::{Command, CoreHandle, Event, ServerEvent, invite, store};
use fireside_proto::{Channel, ChannelKind, ClientMsg, ScheduledText, ServerMsg};

struct Client {
    core: CoreHandle,
    rx: mpsc::Receiver<Event>,
}

impl Client {
    fn start(name: &str, dir: &Path, link: &str) -> anyhow::Result<Self> {
        let paths = store::Paths { dir: dir.to_path_buf() };
        let mut identity = store::load_or_create_identity(&paths.identity())?;
        identity.nickname = name.to_owned();
        let (tx, rx) = mpsc::channel();
        let config = fireside_core::CoreConfig {
            identity,
            paths,
            auto_update_check: false,
            self_mute: true,
            self_deaf: false,
            audio: Default::default(),
        };
        let core = fireside_core::start(config, move |e| {
            let _ = tx.send(e);
        });
        let invite = invite::parse(link).map_err(anyhow::Error::msg)?;
        core.send(Command::Connect {
            server: 1,
            address: invite.address,
            fingerprint: invite.fingerprint,
            privilege_key: None,
        });
        Ok(Self { core, rx })
    }

    fn connected(&self) -> anyhow::Result<(String, Vec<Channel>)> {
        loop {
            match self.rx.recv_timeout(Duration::from_secs(15)).context("no welcome")? {
                Event::Server { event: ServerEvent::Connected { session, channels, users, .. }, .. } => {
                    let me = users.iter().find(|u| u.session == session).context("not in the user list")?;
                    return Ok((me.uid.clone(), channels));
                }
                Event::Server { event: ServerEvent::Rejected(r), .. } => bail!("rejected: {r}"),
                _ => {}
            }
        }
    }

    /// Waits up to `wait` for a server message `pick` accepts.
    fn wait_for<T>(&self, wait: Duration, mut pick: impl FnMut(ServerMsg) -> Option<T>) -> Option<T> {
        let end = Instant::now() + wait;
        while let Ok(event) = self.rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
            if let Event::Server { event: ServerEvent::Message(msg), .. } = event
                && let Some(found) = pick(msg)
            {
                return Some(found);
            }
        }
        None
    }

    fn list(&self) -> anyhow::Result<Vec<ScheduledText>> {
        self.wait_for(Duration::from_secs(5), |m| match m {
            ServerMsg::ScheduledTexts(list) => Some(list),
            _ => None,
        })
        .context("no scheduled list")
    }

    fn send(&self, msg: ClientMsg) {
        self.core.send(Command::Send { server: 1, msg });
    }
}

fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [link, dir] = args.as_slice() else { bail!("usage: scheduled <invite> <scratch dir>") };
    let dir = Path::new(dir);
    let alice = Client::start("alice", &dir.join("alice"), link)?;
    let (alice_uid, channels) = alice.connected()?;
    let first = alice.list()?;
    println!("alice's list after the welcome: {} waiting", first.len());
    let bob = Client::start("bob", &dir.join("bob"), link)?;
    bob.connected()?;

    let text = channels.iter().find(|c| c.kind == ChannelKind::Text).context("no text channel")?.id;
    let schedule = |body: &str, send_at| ClientMsg::ScheduleText {
        channel: text,
        body: body.into(),
        pings: Vec::new(),
        role_pings: Vec::new(),
        send_at,
    };
    let due = unix_now() + 3;
    alice.send(schedule("from the past", due));
    alice.list()?;
    alice.send(schedule("an hour on", unix_now() + 3600));
    let list = alice.list()?;
    println!("alice scheduled: {:?}", list.iter().map(|m| (&m.body, m.send_at)).collect::<Vec<_>>());
    drop(alice);

    let posted = bob
        .wait_for(Duration::from_secs(10), |m| match m {
            ServerMsg::Text(t) if t.body == "from the past" => Some(t),
            _ => None,
        })
        .context("bob never got the scheduled message")?;
    let late = unix_now() - due;
    println!("bob got {:?} from {} ({late}s after it was due)", posted.body, posted.author_nickname);
    if posted.author_uid != alice_uid {
        bail!("posted under the wrong identity");
    }
    if !(0..=2).contains(&late) {
        bail!("posted {late}s after it was due");
    }

    let alice = Client::start("alice", &dir.join("alice"), link)?;
    alice.connected()?;
    let list = alice.list()?;
    let [left] = list.as_slice() else { bail!("expected one left, got {list:?}") };
    if left.body != "an hour on" {
        bail!("wrong one left: {left:?}");
    }
    alice.send(ClientMsg::CancelScheduled { id: left.id });
    if !alice.list()?.is_empty() {
        bail!("cancel didn't empty the list");
    }
    println!("ok: posted on time while its author was away, list follows her back, cancel works");
    Ok(())
}
