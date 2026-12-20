//! Headless client for testing a server end to end.
//!
//! ```text
//! cargo run -p fireside-core --example probe -- "fireside://localhost:7710?fp=..." [privilege-key]
//! ```
//!
//! Connects with the identity in `FIRESIDE_HOME` (or the normal config dir), prints every event,
//! joins the first voice channel, posts a message in the first text channel, fetches history
//! and disconnects.

use std::sync::mpsc;
use std::time::Duration;

use fireside_core::{Command, Event, ServerEvent, invite, store};
use fireside_proto::{ChannelKind, ClientMsg, ServerMsg};

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let link = args.next().unwrap_or_else(|| format!("localhost:{}", fireside_proto::DEFAULT_PORT));
    let mut invite = invite::parse(&link).map_err(anyhow::Error::msg)?;
    if let Some(key) = args.next() {
        invite.privilege_key = Some(key);
    }

    let paths = store::Paths::locate()?;
    let identity = store::load_or_create_identity(&paths.identity())?;
    println!("identity {} (level {}) as {:?}", identity.uid(), identity.security_level(), identity.nickname);

    let (tx, rx) = mpsc::channel();
    let core = fireside_core::start(identity, paths.identity(), move |e| {
        let _ = tx.send(e);
    });
    core.send(Command::Connect {
        server: 1,
        address: invite.address,
        fingerprint: invite.fingerprint,
        privilege_key: invite.privilege_key,
    });

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while let Ok(event) = rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) {
        println!("{event:?}");
        let Event::Server { event, .. } = event else { continue };
        match event {
            ServerEvent::Connected { channels, .. } => {
                if let Some(v) = channels.iter().find(|c| c.kind == ChannelKind::Voice) {
                    core.send(Command::Send { server: 1, msg: ClientMsg::JoinVoice { channel: v.id } });
                }
                if let Some(t) = channels.iter().find(|c| c.kind == ChannelKind::Text) {
                    core.send(Command::Send {
                        server: 1,
                        msg: ClientMsg::SendText { channel: t.id, body: "hello from probe".into() },
                    });
                    core.send(Command::Send { server: 1, msg: ClientMsg::FetchHistory { channel: t.id } });
                }
            }
            ServerEvent::Message(ServerMsg::History { .. }) => {
                core.send(Command::Disconnect { server: 1 });
            }
            ServerEvent::Disconnected { .. } | ServerEvent::Rejected(_) => break,
            _ => {}
        }
    }
    std::thread::sleep(Duration::from_millis(200));
    Ok(())
}
