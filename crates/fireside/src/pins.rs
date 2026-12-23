//! Pinned messages in the app: the panel the pin in a channel's header opens, pinning from a
//! message's hover bar or menu, and keeping each channel's list up to date. Drawing is in
//! `ui/pins.rs`; the protocol is `fireside_proto::pins`.

use fireside_proto::{ChannelId, ClientMsg, MessageId, PINS_SINCE, Permissions, ServerMsg, TextMessage};
use rune::Tx;

use crate::state::{Server, State, Status};

/// The pin button in the channel header, which the panel hangs from.
pub const BUTTON: &str = "chat/pins-button";

#[derive(Default)]
pub struct PinsUi {
    /// The open panel: (server bookmark id, channel). It shows only while that channel is on
    /// screen.
    pub open: Option<(u64, ChannelId)>,
}

impl Server {
    /// Whether this server has pins at all, so the header shows the button.
    pub fn has_pins(&self) -> bool {
        self.status == Status::Online && self.supports(PINS_SINCE)
    }

    /// May you pin and unpin messages in `channel`? The server decides for real.
    pub fn can_pin(&self, channel: ChannelId) -> bool {
        self.has_pins() && self.can_in(channel, Permissions::PIN_MESSAGES)
    }

    /// Keeps the loaded pin lists in step with what the server says about messages.
    pub(crate) fn pins_saw(&mut self, msg: &ServerMsg) {
        match msg {
            ServerMsg::Pins { channel, messages } => {
                self.pins.insert(*channel, messages.clone());
            }
            ServerMsg::PinChanged(changed) => {
                if let Some(m) =
                    self.messages.get_mut(&changed.channel).and_then(|l| l.iter_mut().find(|m| m.id == changed.id))
                {
                    // It comes without reactions; they're as they were.
                    let reactions = std::mem::take(&mut m.reactions);
                    *m = TextMessage { reactions, ..changed.clone() };
                }
                if let Some(list) = self.pins.get_mut(&changed.channel) {
                    list.retain(|m| m.id != changed.id);
                    if changed.pinned.is_some() {
                        list.push(changed.clone());
                        sort(list);
                    }
                }
            }
            ServerMsg::MessageEdited(edited) => {
                let pinned = self.pins.get_mut(&edited.channel).and_then(|l| l.iter_mut().find(|m| m.id == edited.id));
                if let Some(m) = pinned {
                    *m = edited.clone();
                }
            }
            ServerMsg::MessageDeleted { channel, message } => {
                if let Some(list) = self.pins.get_mut(channel) {
                    list.retain(|m| m.id != *message);
                }
            }
            _ => {}
        }
    }
}

/// Most recently pinned first, as the server lists them.
fn sort(list: &mut [TextMessage]) {
    list.sort_by_key(|m| std::cmp::Reverse((m.pinned.as_ref().map_or(0, |p| p.at), m.id)));
}

impl State {
    /// The channel whose pins are showing, if the panel is open on the channel in front of you.
    pub fn pins_panel(&self) -> Option<ChannelId> {
        let server = self.current()?;
        let (id, channel) = self.pins.open?;
        (id == server.bookmark.id && server.text_channel == Some(channel) && server.has_pins()).then_some(channel)
    }

    /// The pin in the channel header: open the channel's pins, or close them.
    pub fn toggle_pins(&mut self) {
        if self.pins_panel().is_some() {
            return self.close_pins();
        }
        let Some(server) = self.current().filter(|s| s.has_pins()) else { return };
        let Some(channel) = server.text_channel else { return };
        self.pins.open = Some((server.bookmark.id, channel));
        // Fetched afresh each time: pins far back in history aren't loaded with it.
        self.send(ClientMsg::FetchPins { channel });
    }

    pub fn close_pins(&mut self) {
        self.pins.open = None;
    }

    /// Pin a message, or unpin it, from its hover bar, its menu or the panel.
    pub fn set_pinned(&mut self, channel: ChannelId, message: MessageId, pinned: bool) {
        if self.current().is_some_and(|s| s.can_pin(channel)) {
            self.send(ClientMsg::SetPinned { channel, message, pinned });
        }
    }

    /// "Jump" on a pin: close the panel and show the message in the channel, loading older
    /// history until it's there.
    pub fn jump_to_pin(&mut self, channel: ChannelId, message: MessageId, tx: &mut Tx) {
        self.close_pins();
        self.jump_to(channel, message, tx);
    }

    /// Asks again for the pins showing in the panel, once the server has forgotten them (after
    /// reconnecting, say).
    pub(crate) fn request_pins(&self) {
        let Some(channel) = self.pins_panel() else { return };
        if self.current().is_some_and(|s| !s.pins.contains_key(&channel)) {
            self.send(ClientMsg::FetchPins { channel });
        }
    }
}

#[cfg(test)]
mod tests {
    use fireside_core::ServerEvent;
    use fireside_core::store::{Bookmark, Settings};
    use fireside_proto::Pin;

    use super::*;
    use crate::state::Page;

    fn message(id: MessageId, pinned_at: Option<i64>) -> TextMessage {
        TextMessage {
            id,
            channel: 1,
            author_uid: "them".into(),
            author_nickname: "them".into(),
            body: format!("m{id}"),
            sent_at: 0,
            pings: Vec::new(),
            mass: None,
            role_pings: Vec::new(),
            reply: None,
            edited_at: None,
            pinned: pinned_at.map(|at| Pin { by_uid: "mod".into(), by_nickname: "Mod".into(), at }),
            reactions: Vec::new(),
            attachments: Vec::new(),
        }
    }

    fn state() -> State {
        let me = fireside_core::IdentitySummary {
            uid: "me".into(),
            nickname: "me".into(),
            security_level: 8,
            avatar: None,
            profile: Default::default(),
        };
        let mut s = State::new(me, Vec::new(), Settings::default(), None, None, None);
        let bookmark = Bookmark { id: 1, name: "a".into(), address: "a.example:7710".into(), fingerprint: None };
        s.servers.push(Server::new(bookmark));
        s.selected = Some(0);
        s.page = Page::Server;
        s.servers[0].text_channel = Some(1);
        s.servers[0].status = Status::Online;
        s.servers[0].session = Some(1);
        s.servers[0].protocol = PINS_SINCE;
        s
    }

    fn apply(s: &mut State, msg: ServerMsg) {
        s.apply(fireside_core::Event::Server { server: 1, event: ServerEvent::Message(msg) });
    }

    fn pinned(s: &State) -> Vec<MessageId> {
        s.servers[0].pins[&1].iter().map(|m| m.id).collect()
    }

    #[test]
    fn the_list_follows_pins_edits_and_deletes() {
        let mut s = state();
        apply(&mut s, ServerMsg::History { channel: 1, messages: vec![message(1, None), message(2, None)] });
        apply(&mut s, ServerMsg::Pins { channel: 1, messages: vec![message(5, Some(20)), message(3, Some(10))] });
        assert_eq!(pinned(&s), [5, 3]);

        // Pinning one in the loaded history marks it there, and puts it first in the list.
        apply(&mut s, ServerMsg::PinChanged(message(1, Some(30))));
        assert_eq!(pinned(&s), [1, 5, 3]);
        assert!(s.servers[0].messages[&1][0].pinned.is_some());

        // An edit shows in the list; unpinning and deleting take them off it.
        apply(&mut s, ServerMsg::MessageEdited(TextMessage { body: "fixed".into(), ..message(5, Some(20)) }));
        assert_eq!(s.servers[0].pins[&1][1].body, "fixed");
        apply(&mut s, ServerMsg::PinChanged(message(1, None)));
        assert!(s.servers[0].messages[&1][0].pinned.is_none());
        apply(&mut s, ServerMsg::MessageDeleted { channel: 1, message: 3 });
        assert_eq!(pinned(&s), [5]);
    }

    #[test]
    fn the_panel_belongs_to_its_channel() {
        let mut s = state();
        s.toggle_pins();
        assert_eq!(s.pins_panel(), Some(1));
        // Another channel on screen hides it; it doesn't follow you there.
        s.select_text_channel(2);
        assert_eq!(s.pins_panel(), None);
        s.servers[0].text_channel = Some(1);
        assert_eq!(s.pins_panel(), None);
        s.toggle_pins();
        s.toggle_pins();
        assert_eq!(s.pins_panel(), None);
        // A server from before pins has no panel.
        s.servers[0].protocol = PINS_SINCE - 1;
        s.toggle_pins();
        assert_eq!(s.pins_panel(), None);
    }

    #[test]
    fn reconnecting_forgets_the_lists() {
        let mut s = state();
        apply(&mut s, ServerMsg::Pins { channel: 1, messages: vec![message(5, Some(20))] });
        s.apply(fireside_core::Event::Server {
            server: 1,
            event: ServerEvent::Disconnected { reason: "disconnected".into() },
        });
        assert!(s.servers[0].pins.is_empty());
    }
}
