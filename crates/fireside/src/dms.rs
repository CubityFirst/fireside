//! Direct messages in the app: the UI's copy of the core's conversations, and what the user can
//! do with them. Drawing is in `ui/dms.rs`.

use std::collections::{BTreeSet, HashMap};

use fireside_core::dm::MessageId as DmId;
use fireside_core::dm::{Change, Conversation, DmCommand, DmEvent};
use fireside_core::{Command, ServerId};
use rune::{PointerPress, PopupItem, PopupMenu, TextEdit, Tx};

use crate::attach::Spot;
use crate::state::{Page, Server, State, Status};

pub struct Dms {
    /// By peer UID.
    pub conversations: HashMap<String, Conversation>,
    /// Peers reachable through a connected server right now.
    pub reachable: BTreeSet<String>,
    /// The open conversation.
    pub selected: Option<String>,
    pub draft: TextEdit,
    /// Latest refusal or failure per conversation. Cleared once nothing is queued.
    pub problems: HashMap<String, String>,
    /// Why a conversation couldn't be written to disk, until it is.
    pub unsaved: HashMap<String, String>,
}

impl Default for Dms {
    fn default() -> Self {
        Self {
            conversations: HashMap::new(),
            reachable: BTreeSet::new(),
            selected: None,
            draft: TextEdit::new(""),
            problems: HashMap::new(),
            unsaved: HashMap::new(),
        }
    }
}

impl Dms {
    pub fn total_unread(&self) -> u32 {
        self.conversations.values().map(|c| c.unread).sum()
    }

    /// Newest activity first.
    pub fn sorted(&self) -> Vec<&Conversation> {
        let mut list: Vec<&Conversation> = self.conversations.values().collect();
        list.sort_by(|a, b| {
            b.last_sent_at()
                .cmp(&a.last_sent_at())
                .then_with(|| a.contact.nickname.to_lowercase().cmp(&b.contact.nickname.to_lowercase()))
        });
        list
    }

    pub fn current(&self) -> Option<&Conversation> {
        self.selected.as_ref().and_then(|uid| self.conversations.get(uid))
    }
}

impl State {
    /// Opens the direct messages page, on the last conversation (or the newest one).
    pub fn open_dms(&mut self) {
        self.close_settings();
        if self.dms.current().is_none() {
            self.dms.selected = self.dms.sorted().first().map(|c| c.contact.uid.clone());
        }
        self.page = Page::Dms;
        self.mark_dm_read();
    }

    pub fn select_dm(&mut self, uid: &str) {
        self.close_settings();
        if self.dms.selected.as_deref() != Some(uid) {
            self.dms.draft.clear();
        }
        self.dms.selected = Some(uid.to_owned());
        self.page = Page::Dms;
        self.mark_dm_read();
    }

    /// "Message" in someone's right-click menu. The core checks their key and answers with
    /// `Opened`, which switches to the conversation.
    pub fn message_user(&mut self, server: ServerId, uid: String) {
        if self.dms.conversations.contains_key(&uid) {
            self.select_dm(&uid);
        } else {
            self.command(Command::Dm(DmCommand::Open { server, uid }));
        }
    }

    pub fn send_dm(&mut self) {
        let Some(peer) = self.dms.selected.clone() else { return };
        let body = self.dms.draft.text.trim().to_owned();
        let Ok(files) = self.files_ready(&Spot::Dm(peer.clone())) else { return };
        if body.is_empty() && !files {
            return;
        }
        if body.len() > fireside_proto::MAX_TEXT_LEN {
            let problem = format!("That message is too long (over {} bytes).", fireside_proto::MAX_TEXT_LEN);
            self.dms.problems.insert(peer, problem);
            return;
        }
        let reply = self.current_dm_reply();
        self.cancel_dm_reply();
        if files {
            self.send_dm_with_files(peer, body, reply);
        } else {
            self.command(Command::Dm(DmCommand::Send { peer, body, reply }));
        }
        self.dms.draft.clear();
    }

    /// Right-click on a direct message: reply to it or copy it.
    pub fn dm_message_menu(&mut self, message: DmId, at: PointerPress, tx: &mut Tx) {
        let Some(m) = self.dms.current().and_then(|c| c.messages.iter().find(|m| m.id == message)) else { return };
        let body = m.body.clone();
        let menu = PopupMenu::new()
            .item(PopupItem::new("reply", "Reply"))
            .separator()
            .item(PopupItem::new("copy", "Copy text"));
        tx.popup_menu(menu, at, move |s: &mut State, pick, tx| match pick {
            Some("reply") => s.dm_reply_to(message, tx),
            Some("copy") => tx.copy(body.clone()),
            _ => {}
        });
    }

    fn mark_dm_read(&mut self) {
        let Some(c) = self.dms.selected.as_ref().and_then(|uid| self.dms.conversations.get_mut(uid)) else { return };
        if c.unread > 0 {
            c.unread = 0;
            let peer = c.contact.uid.clone();
            self.command(Command::Dm(DmCommand::MarkRead { peer }));
        }
    }

    /// Connected servers a message to `peer` would go through right now.
    pub fn dm_servers(&self, peer: &str) -> impl Iterator<Item = &Server> {
        let contact = self.dms.conversations.get(peer).map(|c| &c.contact);
        self.servers.iter().filter(move |sv| {
            sv.status == Status::Online
                && sv.info.as_ref().is_some_and(|i| i.direct_messages)
                && contact
                    .is_some_and(|c| c.seen_on.contains(&sv.bookmark.id) || sv.users.iter().any(|u| u.uid == c.uid))
        })
    }

    /// Their names.
    pub fn dm_routes(&self, peer: &str) -> Vec<String> {
        self.dm_servers(peer).map(|sv| sv.bookmark.name.clone()).collect()
    }

    /// The name of a saved server, for messages about it.
    fn server_name(&self, id: ServerId) -> Option<&str> {
        self.servers.iter().find(|s| s.bookmark.id == id).map(|s| s.bookmark.name.as_str())
    }

    pub(crate) fn apply_dm(&mut self, event: DmEvent) {
        match event {
            DmEvent::Conversation(c) => {
                let uid = c.contact.uid.clone();
                if !c.has_queued() {
                    self.dms.problems.remove(&uid);
                }
                self.dms.unsaved.remove(&uid);
                self.dms.conversations.insert(uid.clone(), *c);
                self.search.dms_changed();
                if self.page == Page::Dms && self.dms.selected.as_deref() == Some(uid.as_str()) {
                    self.mark_dm_read();
                }
            }
            DmEvent::Changed { peer, change } => {
                // The core sends the whole of a new one first. This is about one that's gone from
                // here, with the identity it belongs to.
                let Some(c) = self.dms.conversations.get_mut(&peer) else { return };
                let added = matches!(change, Change::Added { .. });
                c.apply(change);
                if self.dms.problems.contains_key(&peer) && !c.has_queued() {
                    self.dms.problems.remove(&peer);
                }
                if added {
                    self.search.dms_changed();
                }
                if self.page == Page::Dms && self.dms.selected.as_deref() == Some(peer.as_str()) {
                    self.mark_dm_read();
                }
            }
            DmEvent::Reachable(reachable) => self.dms.reachable = reachable,
            DmEvent::Opened(uid) => self.select_dm(&uid),
            DmEvent::Problem { peer, server, message } => {
                let text = match server.and_then(|id| self.server_name(id)) {
                    Some(name) => format!("{name}: {message}"),
                    None => message,
                };
                if self.dms.conversations.contains_key(&peer) {
                    self.dms.problems.insert(peer, text);
                } else {
                    self.error = Some(format!("Couldn't open a conversation: {text}"));
                }
            }
            DmEvent::NotSaved { peer, reason } => drop(self.dms.unsaved.insert(peer, reason)),
            DmEvent::Notice(text) => self.show_error(text),
        }
    }
}

#[cfg(test)]
mod tests {
    use fireside_core::dm::{Change, DmCommand, DmEvent, DmMessage};
    use fireside_core::store::Settings;
    use fireside_core::{Command, Event, IdentitySummary, store::Bookmark};

    use crate::state::State;

    /// Only what changed is told, and the app's copy ends up the same as the core's.
    #[test]
    fn changes_reach_the_apps_copy() {
        let mut s = crate::offline_state();
        crate::dms(&mut s);
        let (core, mut commands) = fireside_core::CoreHandle::detached();
        s.core = Some(core);
        let mut told = move || {
            std::iter::from_fn(|| commands.try_recv().ok())
                .filter(|c| matches!(c, Command::Dm(DmCommand::MarkRead { .. })))
                .count()
        };
        let mut core = s.dms.current().unwrap().clone();
        let peer = core.contact.uid.clone();
        core.messages.retain(|m| !m.queued());
        core.unread = 0;
        s.apply(Event::Dm(DmEvent::Conversation(Box::new(core.clone()))));
        told();
        let mut happen = |s: &mut State, change: Change| {
            core.apply(change.clone());
            s.apply(Event::Dm(DmEvent::Changed { peer: peer.clone(), change }));
            assert_eq!(s.dms.conversations[&peer].messages, core.messages);
            peer.clone()
        };
        let message = |n: u8, outgoing| DmMessage {
            id: [n; 16],
            outgoing,
            sent_at: i64::MAX,
            body: format!("zebra {n}"),
            stored_on: vec![],
            reply: None,
            attachments: vec![],
            files_on: vec![],
        };
        s.search.dm_text = rune::TextEdit::new("zebra");
        assert_eq!(s.dm_hits().unwrap().hits.len(), 0);

        // Sent, refused for now, then stored: only then is the refusal gone.
        let peer = happen(&mut s, Change::Added { messages: vec![message(1, true)], unread: 0 });
        assert_eq!(s.dm_hits().unwrap().hits.len(), 1, "a search finds it");
        let problem = DmEvent::Problem { peer: peer.clone(), server: None, message: "not now".into() };
        s.apply(Event::Dm(problem));
        happen(&mut s, Change::Added { messages: vec![message(2, false)], unread: 1 });
        assert!(s.dms.problems.contains_key(&peer));
        assert_eq!((s.dms.conversations[&peer].unread, told()), (0, 1), "it's open, so it's read");
        happen(&mut s, Change::Stored { id: [1; 16], server: 1 });
        assert!(!s.dms.problems.contains_key(&peer));

        // Not looking at it.
        s.page = crate::state::Page::Server;
        happen(&mut s, Change::Added { messages: vec![message(3, false)], unread: 1 });
        assert_eq!((s.dms.conversations[&peer].unread, told()), (1, 0));
        happen(&mut s, Change::Read);
        assert_eq!(s.dms.conversations[&peer].unread, 0);

        // The last of the identity you've just switched from.
        s.dms = Default::default();
        s.apply(Event::Dm(DmEvent::Changed { peer, change: Change::Read }));
        assert!(s.dms.conversations.is_empty());
    }

    #[test]
    fn a_removed_servers_id_is_never_reused() {
        let me = IdentitySummary {
            uid: "me".into(),
            nickname: "me".into(),
            security_level: 8,
            avatar: None,
            profile: Default::default(),
        };
        let bookmark = Bookmark { id: 1, name: "a".into(), address: "a.example:7710".into(), fingerprint: None };
        let mut s = State::new(me, vec![bookmark], Settings::default(), None, None, None);
        s.add_input = rune::TextEdit::new("b.example:7710");
        s.submit_add();
        let removed = s.servers[1].bookmark.id;
        s.remove_server(removed);
        s.add_input = rune::TextEdit::new("c.example:7710");
        s.submit_add();
        assert_eq!(s.servers.len(), 2);
        assert!(s.servers[1].bookmark.id > removed, "contacts' servers would point at the new one");
        // Nor by the invite the app starts with, once it has forgotten which there were.
        let mut s = State::new(s.me, Vec::new(), Settings::default(), None, None, None);
        s.add_startup_invite("d.example:7710");
        assert_ne!(s.servers[0].bookmark.id, 1);
    }
}
