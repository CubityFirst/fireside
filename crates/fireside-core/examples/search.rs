//! End-to-end check of message search and jumping to old messages against a running server, with
//! two identities.
//!
//! ```text
//! cargo run -p fireside-core --example search -- "<admin invite>" <scratch dir>
//! ```
//!
//! The invite needs an admin privilege key (`fireside-server token`). Alice, the admin, makes a
//! channel only she can see and writes in both that and the first text channel. Bob searches:
//! words, a phrase, by author, channel and date, a page at a time. He never gets anything from the
//! hidden channel, neither by searching nor by asking for a message's surroundings. Edits and
//! deletions change what's found at once, and hiding the first channel ends it all.

use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use fireside_core::message_link::{self, MessageLink};
use fireside_core::{Command, CoreHandle, Event, ServerEvent, invite, store};
use fireside_proto::{
    AdminAction, Channel, ChannelId, ChannelKind, ClientMsg, EVERYONE_ROLE, MessageId, Permissions, SearchQuery,
    ServerMsg, TextMessage,
};

struct Client {
    core: CoreHandle,
    rx: mpsc::Receiver<Event>,
    searches: u32,
}

type Page = (Vec<TextMessage>, Option<MessageId>);

impl Client {
    fn start(name: &str, dir: &Path, link: &invite::Invite, key: bool) -> anyhow::Result<Self> {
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
        core.send(Command::Connect {
            server: 1,
            address: link.address.clone(),
            fingerprint: link.fingerprint.clone(),
            privilege_key: link.privilege_key.clone().filter(|_| key),
        });
        Ok(Self { core, rx, searches: 0 })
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

    fn send(&self, msg: ClientMsg) {
        self.core.send(Command::Send { server: 1, msg });
    }

    /// The first server message `pick` accepts, within 10 seconds.
    fn wait_for<T>(&self, what: &str, mut pick: impl FnMut(ServerMsg) -> Option<T>) -> anyhow::Result<T> {
        let end = Instant::now() + Duration::from_secs(10);
        while let Ok(event) = self.rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
            match event {
                Event::Server { event: ServerEvent::Message(ServerMsg::Error { message: why }), .. } => {
                    bail!("the server refused, waiting for {what}: {why}")
                }
                Event::Server { event: ServerEvent::Message(msg), .. } => {
                    if let Some(found) = pick(msg) {
                        return Ok(found);
                    }
                }
                _ => {}
            }
        }
        bail!("{what} never came")
    }

    /// Says something and waits until it's posted.
    fn say(&self, channel: ChannelId, body: &str) -> anyhow::Result<TextMessage> {
        self.send(ClientMsg::SendText {
            channel,
            body: body.into(),
            pings: Vec::new(),
            role_pings: Vec::new(),
            reply_to: None,
            attachments: Vec::new(),
        });
        self.wait_for(&format!("the message \"{body}\""), |m| match m {
            ServerMsg::Text(t) if t.body == body => Some(t),
            _ => None,
        })
    }

    fn page(&mut self, query: &SearchQuery, before: Option<MessageId>) -> anyhow::Result<Result<Page, String>> {
        self.searches += 1;
        let asked = self.searches;
        self.send(ClientMsg::SearchMessages { id: asked, query: query.clone(), before });
        self.wait_for("a search's answer", |m| match m {
            ServerMsg::SearchResults { id, messages, next } if id == asked => Some(Ok((messages, next))),
            ServerMsg::SearchFailed { id, reason } if id == asked => Some(Err(reason)),
            _ => None,
        })
    }

    /// Everything a search finds, over all its pages.
    fn search(&mut self, query: &SearchQuery) -> anyhow::Result<Vec<String>> {
        let (mut all, mut before) = (Vec::new(), None);
        loop {
            let (found, next) = self.page(query, before)?.map_err(anyhow::Error::msg)?;
            all.extend(found.into_iter().map(|m| m.body));
            if next.is_none() {
                return Ok(all);
            }
            ensure!(next != before, "the same page again");
            before = next;
        }
    }

    fn around(&self, channel: ChannelId, message: MessageId) -> anyhow::Result<(Vec<TextMessage>, bool, bool)> {
        self.send(ClientMsg::FetchHistoryAround { channel, message });
        self.wait_for("the messages around one", |m| match m {
            ServerMsg::HistoryAround { channel: c, message: of, messages, start, end }
                if (c, of) == (channel, message) =>
            {
                Some((messages, start, end))
            }
            _ => None,
        })
    }

    fn channels(&self, what: &str, mut pick: impl FnMut(&[Channel]) -> Option<ChannelId>) -> anyhow::Result<ChannelId> {
        self.wait_for(what, |m| match m {
            ServerMsg::ChannelsUpdated(list) => pick(&list),
            _ => None,
        })
    }
}

fn words(text: &str) -> SearchQuery {
    SearchQuery { text: text.into(), ..Default::default() }
}

fn hide(channel: ChannelId) -> ClientMsg {
    ClientMsg::Admin(AdminAction::SetChannelOverwrite {
        channel,
        role: EVERYONE_ROLE,
        allow: Permissions::default(),
        deny: Permissions::VIEW_CHANNELS,
        change: Permissions::VIEW_CHANNELS,
    })
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [link, dir] = args.as_slice() else { bail!("usage: search <admin invite> <scratch dir>") };
    let dir = Path::new(dir);
    let link = invite::parse(link).map_err(anyhow::Error::msg)?;
    let alice = Client::start("alice", &dir.join("alice"), &link, true)?;
    let (alice_uid, channels) = alice.connected()?;
    let open = channels.iter().find(|c| c.kind == ChannelKind::Text).context("no text channel")?.id;
    alice.send(ClientMsg::Admin(AdminAction::CreateChannel {
        name: "vault".into(),
        kind: ChannelKind::Text,
        category: None,
    }));
    let vault = alice.channels("the new channel", |list| list.iter().find(|c| c.name == "vault").map(|c| c.id))?;
    alice.send(hide(vault));
    alice.channels("the override", |list| {
        list.iter().find(|c| c.id == vault && !c.overwrites.is_empty()).map(|c| c.id)
    })?;

    let first = alice.say(open, "The lantern code is on the noticeboard")?;
    let secret = alice.say(vault, "lantern spare key: under the mat")?;
    // Nobody may send more than a few at once, so several people do.
    for writer in 0..7 {
        let name = format!("writer{writer}");
        let client = Client::start(&name, &dir.join(&name), &link, false)?;
        client.connected()?;
        for i in 0..10 {
            client.say(open, &format!("filler {writer} {i}"))?;
        }
    }
    let last = alice.say(open, "who took the lanterns?")?;
    println!("there are 73 messages, one of them where bob can't look");

    let mut bob = Client::start("bob", &dir.join("bob"), &link, false)?;
    let (bob_uid, seen) = bob.connected()?;
    ensure!(!seen.iter().any(|c| c.id == vault), "bob can see the vault");
    let mine = bob.say(open, "I have a lantern of my own")?;

    let all = bob.search(&words("lantern"))?;
    ensure!(all == [mine.body.as_str(), &last.body, &first.body], "newest first, without the vault: {all:?}");
    ensure!(bob.search(&words("\"lantern code\""))? == [first.body.as_str()], "a phrase");
    ensure!(bob.search(&words("mat under"))?.is_empty(), "found the vault's message");
    let by = |uid: &str| SearchQuery { author: Some(uid.into()), ..words("lantern") };
    ensure!(bob.search(&by(&bob_uid))? == [mine.body.as_str()], "by author");
    ensure!(bob.search(&by(&alice_uid))?.len() == 2, "by the other author");
    let until = SearchQuery { until: Some(first.sent_at - 3600), ..words("lantern") };
    ensure!(bob.search(&until)?.is_empty(), "before any was written");
    let since = SearchQuery { since: Some(first.sent_at - 3600), channel: Some(open), ..words("lantern") };
    ensure!(bob.search(&since)?.len() == 3, "in the last hour, in one channel");
    let there = SearchQuery { channel: Some(vault), ..words("lantern") };
    ensure!(!matches!(bob.page(&there, None)?, Ok((found, _)) if !found.is_empty()), "searched the vault");
    ensure!(bob.search(&words("filler"))?.len() == 70, "every page of a long answer");
    let refused = bob.page(&words("  "), None)?.err().context("an empty search was run")?;
    println!("bob's searches, filters and pages are right; an empty one: {refused:?}");

    // A link Alice copies, and what Bob's app asks for when he opens it.
    let copied = MessageLink {
        address: link.address.clone(),
        fingerprint: link.fingerprint.clone(),
        channel: first.channel,
        message: first.id,
    };
    let opened = message_link::parse(&copied.to_url().context("no link")?).context("not a link")?;
    ensure!(opened == copied, "the link changed on the way");
    let (around, start, end) = bob.around(opened.channel, opened.message)?;
    ensure!(around.iter().any(|m| m.id == first.id) && start && !end, "the first message's surroundings");
    let (around, _, end) = bob.around(open, mine.id)?;
    ensure!(around.last().is_some_and(|m| m.id == mine.id) && end, "the last message's surroundings");
    // The same answer for a hidden message as for one that never was.
    let hidden = bob.around(vault, secret.id)?;
    let nowhere = bob.around(vault + 1000, secret.id)?;
    ensure!(hidden == nowhere && hidden.0.is_empty(), "told about the vault: {hidden:?}");
    println!("bob jumps straight to a message 72 back, and learns nothing about the hidden one");

    alice.send(ClientMsg::EditMessage {
        channel: open,
        message: first.id,
        body: "The torch code is on the noticeboard".into(),
        pings: Vec::new(),
        role_pings: Vec::new(),
    });
    bob.wait_for("the edit", |m| matches!(m, ServerMsg::MessageEdited(_)).then_some(()))?;
    alice.send(ClientMsg::DeleteMessage { channel: open, message: last.id });
    bob.wait_for("the deletion", |m| matches!(m, ServerMsg::MessageDeleted { .. }).then_some(()))?;
    ensure!(bob.search(&words("lantern"))? == [mine.body.as_str()], "after an edit and a deletion");
    ensure!(bob.search(&words("torch"))?.len() == 1, "the edited text");

    alice.send(hide(open));
    bob.wait_for("the channel going away", |m| match m {
        ServerMsg::ChannelsUpdated(list) => (!list.iter().any(|c| c.id == open)).then_some(()),
        _ => None,
    })?;
    ensure!(bob.search(&words("lantern"))?.is_empty(), "found something in a channel that's now hidden");
    ensure!(bob.around(open, mine.id)?.0.is_empty(), "read a channel that's now hidden");
    println!("ok: edits, deletions and hiding a channel take effect at once");
    Ok(())
}
