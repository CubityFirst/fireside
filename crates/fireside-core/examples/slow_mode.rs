//! End-to-end check of slow mode against a running server, as a hand-crafted client would see it.
//!
//! ```text
//! cargo run -p fireside-core --example slow_mode -- "<invite>" set 10 [privilege-key]
//! cargo run -p fireside-core --example slow_mode -- "<invite>" burst 5 [label]
//! ```
//!
//! Uses the identity in `FIRESIDE_HOME`. Both work on the server's first text channel.
//!
//! - `set <secs>` changes its slow mode (needs the admin group) and prints what the server
//!   stored.
//! - `burst <n>` sends `n` messages back to back without waiting, the way the real client never
//!   would, then prints which were stored and which were refused with what wait.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use fireside_core::{Command, Event, ServerEvent, invite, store};
use fireside_proto::{AdminAction, Channel, ChannelKind, ClientMsg, ServerMsg};

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [link, command, value, rest @ ..] = args.as_slice() else {
        anyhow::bail!("usage: slow_mode <invite> set <secs> [privilege-key] | burst <n> [label]");
    };
    let value: u32 = value.parse()?;
    let mut invite = invite::parse(link).map_err(anyhow::Error::msg)?;
    if command == "set" {
        invite.privilege_key = rest.first().cloned();
    }
    let label = if command == "burst" { rest.first().cloned().unwrap_or_default() } else { String::new() };

    let paths = store::Paths::locate()?;
    let identity = store::load_or_create_identity(&paths.identity())?;
    let uid = identity.uid().to_string();
    println!("identity {uid} as {:?}", identity.nickname);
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
    let send = |msg| core.send(Command::Send { server: 1, msg });
    core.send(Command::Connect {
        server: 1,
        address: invite.address,
        fingerprint: invite.fingerprint,
        privilege_key: invite.privilege_key,
    });

    let mut text: Option<Channel> = None;
    let mut stored = Vec::new();
    let mut refused = Vec::new();
    let mut settle: Option<Instant> = None;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let wait = settle.unwrap_or(deadline).min(deadline).saturating_duration_since(Instant::now());
        let Ok(event) = rx.recv_timeout(wait) else { break };
        let Event::Server { event, .. } = event else { continue };
        match event {
            ServerEvent::Connected { channels, roles, .. } => {
                let t = channels.into_iter().find(|c| c.kind == ChannelKind::Text).expect("no text channel");
                let roles: Vec<&str> = roles.iter().map(|r| r.name.as_str()).collect();
                println!("connected; roles {roles:?}; #{} has slow mode {}s", t.name, t.slow_mode_secs);
                if command == "set" {
                    send(ClientMsg::Admin(AdminAction::UpdateChannel {
                        channel: t.id,
                        name: t.name.clone(),
                        voice: t.voice,
                        topic: t.topic.clone(),
                        slow_mode_secs: value,
                    }));
                } else {
                    let sent = Instant::now();
                    for i in 1..=value {
                        send(ClientMsg::SendText {
                            channel: t.id,
                            body: format!("{label}#{i}"),
                            pings: Vec::new(),
                            role_pings: Vec::new(),
                            reply_to: None,
                            attachments: Vec::new(),
                        });
                    }
                    println!("sent {value} messages in {:?}", sent.elapsed());
                    // Replies come in order; history after the last one shows what was stored.
                    send(ClientMsg::FetchHistory { channel: t.id });
                }
                text = Some(t);
            }
            ServerEvent::Message(ServerMsg::ChannelsUpdated(channels)) if command == "set" => {
                let id = text.as_ref().map(|t| t.id);
                if let Some(t) = channels.iter().find(|c| Some(c.id) == id) {
                    println!("server stored slow mode {}s for #{} (asked for {value}s)", t.slow_mode_secs, t.name);
                    break;
                }
            }
            ServerEvent::Message(ServerMsg::Text(m)) if m.author_uid == uid => {
                println!("  stored:  {:?} (id {})", m.body, m.id);
                stored.push(m.body);
            }
            ServerEvent::Message(ServerMsg::TextTooSoon { retry_after_ms, reason, .. }) => {
                println!("  refused: TextTooSoon {{ retry_after_ms: {retry_after_ms}, reason: {reason:?} }}");
                refused.push(retry_after_ms);
            }
            ServerEvent::Message(ServerMsg::Error { message }) => println!("  error: {message}"),
            ServerEvent::Message(ServerMsg::History { messages, .. }) => {
                let mine: Vec<&str> = messages
                    .iter()
                    .filter(|m| m.author_uid == uid && m.body.starts_with(&format!("{label}#")))
                    .map(|m| m.body.as_str())
                    .collect();
                println!("history has {} of this burst's messages: {mine:?}", mine.len());
                // Anything still in flight (there shouldn't be) gets a moment.
                settle = Some(Instant::now() + Duration::from_millis(300));
            }
            ServerEvent::Rejected(reason) => anyhow::bail!("rejected: {reason}"),
            ServerEvent::Disconnected { reason } => anyhow::bail!("disconnected: {reason}"),
            _ => {}
        }
    }
    if command == "burst" {
        println!(
            "burst summary: sent {value}, stored {}, refused {} (waits {refused:?} ms)",
            stored.len(),
            refused.len()
        );
    }
    core.send(Command::Disconnect { server: 1 });
    std::thread::sleep(Duration::from_millis(300));
    Ok(())
}
