//! Headless scenes of voice channels' chats, with made-up people and generated pictures.

use fireside_core::notifications::Level;
use fireside_core::{Event, ServerEvent};
use fireside_proto::{Channel, ChannelId, Permissions, ServerMsg, TextMessage};
use rune::{TextEdit, Tx};

use crate::notify::Change;
use crate::state::{ServerTab, State};

const LOUNGE: ChannelId = 3;

fn apply(s: &mut State, msg: ServerMsg) {
    s.apply(Event::Server { server: 1, event: ServerEvent::Message(msg) });
}

pub(super) fn edit_channel(s: &mut State, id: ChannelId, edit: impl FnOnce(&mut Channel)) {
    let mut channels = s.servers[0].channels.clone();
    edit(channels.iter_mut().find(|c| c.id == id).expect("demo channel"));
    apply(s, ServerMsg::ChannelsUpdated(channels));
}

fn messages() -> Vec<TextMessage> {
    let now = crate::state::unix_now();
    let lines = [
        ("Wren", "is there a call tonight? can't talk but I'd like to listen in"),
        ("Juniper", "Yes! Lounge at nine, bring the map"),
        ("Moss", "mic's broken, so I'll type here"),
        ("Juniper", "Here's the plan: https://example.com/raid-notes"),
        ("kestrel", "left side first, then the bridge"),
        ("Moss", "**left**, got it"),
    ];
    let message = |(i, (who, body)): (usize, &(&str, &str))| TextMessage {
        channel: LOUNGE,
        ..crate::chat_message(1_100 + i as i64, who, now - 900 + i as i64 * 90, body, None)
    };
    lines.iter().enumerate().map(message).collect()
}

/// A server with voice chats, on which Lounge has some messages.
fn with_messages(s: &mut State) {
    s.servers[0].protocol = fireside_proto::PROTOCOL_VERSION;
    s.servers[0].messages.insert(LOUNGE, messages());
}

fn in_call(s: &mut State) {
    crate::call_grid(s);
    with_messages(s);
}

/// In Lounge with cameras on, and its chat beside them.
pub fn beside_call(s: &mut State) {
    in_call(s);
    s.toggle_call_chat();
    s.draft = TextEdit::new("");
}

/// The same with the chat closed, and something new in it and in Listening Party's.
pub fn unread(s: &mut State) {
    in_call(s);
    crate::behind(&mut s.servers[0], LOUNGE, 4, 0);
    crate::behind(&mut s.servers[0], 4, 3, 2);
}

/// Watching a screen share with the chat beside it.
pub fn watching(s: &mut State) {
    crate::watching(s);
    with_messages(s);
    s.toggle_call_chat();
}

/// The same with a stream that has sound.
pub fn watching_sound(s: &mut State) {
    crate::watching_sound(s);
    with_messages(s);
    s.toggle_call_chat();
}

/// The same with your own screen shared and everyone's cameras on: more than fits under it.
pub fn watching_cameras(s: &mut State) {
    crate::watching_in_a_full_call(s);
    with_messages(s);
    s.toggle_call_chat();
}

/// Beside a call where only some roles may write.
pub fn read_only(s: &mut State) {
    beside_call(s);
    crate::set_roles(s, crate::demo_roles(), &[crate::MEMBER]);
    let deny = fireside_proto::Overwrite {
        role: fireside_proto::EVERYONE_ROLE,
        allow: Permissions::NONE,
        deny: Permissions::SEND_MESSAGES,
    };
    edit_channel(s, LOUNGE, |c| c.overwrites = vec![deny]);
}

/// Long names and words that don't break.
pub fn long_names(s: &mut State) {
    beside_call(s);
    edit_channel(s, LOUNGE, |c| {
        c.name = "The Lounge With An Uncommonly Long Name For Everyone".into();
        c.slow_mode_secs = 30;
    });
    let id = s.servers[0].users.iter().position(|u| u.nickname == "Juniper").expect("demo user");
    s.servers[0].users[id].nickname = "Juniper of the Northern Reaches and Beyond".into();
    let list = s.servers[0].messages.get_mut(&LOUNGE).expect("just filled");
    list[3].body = "https://example.com/a/very/long/path/that/never/seems/to/end/or/break/anywhere/at/all.html".into();
}

/// Waiting out slow mode, with something typed.
pub fn slow_mode(s: &mut State) {
    beside_call(s);
    crate::set_roles(s, crate::demo_roles(), &[crate::MEMBER]);
    edit_channel(s, LOUNGE, |c| c.slow_mode_secs = 30);
    s.draft = TextEdit::new("on my way");
    s.send_draft();
    s.draft = TextEdit::new("one more thing");
}

/// Search, opened from the call's chat, has its place.
pub fn search(s: &mut State) {
    beside_call(s);
    s.toggle_search(&mut Tx::default());
}

/// Lounge's pinned messages, over the call.
pub fn pins(s: &mut State) {
    beside_call(s);
    s.toggle_pins();
    let mut pinned = messages();
    pinned.truncate(2);
    for m in &mut pinned {
        m.pinned = Some(fireside_proto::Pin { by_uid: String::new(), by_nickname: "Juniper".into(), at: m.sent_at });
    }
    apply(s, ServerMsg::Pins { channel: LOUNGE, messages: pinned });
}

/// The GIF picker from the call's chat.
pub fn gifs(s: &mut State) {
    beside_call(s);
    crate::open_gif_picker(s, "fire", crate::ui::gif_picker::Results::Idle);
    let gifs = crate::demo_gifs(s, &["Fire Breathing", "This Is Fine", "Fireworks", "Hot Hot Hot"]);
    if let Some(p) = &mut s.gifs.picker {
        p.results = crate::shown("fire", gifs, false);
    }
}

/// Listening Party's chat without being in its call.
pub fn outside_call(s: &mut State) {
    crate::demo(s);
    with_messages(s);
    let mut list = messages();
    for m in &mut list {
        m.channel = 4;
    }
    s.servers[0].messages.insert(4, list);
    crate::behind(&mut s.servers[0], LOUNGE, 4, 0);
    s.select_text_channel(4);
}

/// Nobody has written in AFK's yet.
pub fn empty(s: &mut State) {
    crate::demo(s);
    with_messages(s);
    s.servers[0].messages.insert(5, Vec::new());
    s.select_text_channel(5);
}

/// Beside a call whose chat is muted for an hour. Listening Party's always is, and has news.
pub fn muted(s: &mut State) {
    beside_call(s);
    crate::behind(&mut s.servers[0], 4, 3, 2);
    s.change_notify(1, Some(LOUNGE), Change::ForAWhile(Level::Nothing, 60));
    s.change_notify(1, Some(4), Change::Level(Some(Level::Nothing)));
}

/// Voice channels among the others on the settings page.
pub fn notifications(s: &mut State) {
    crate::demo(s);
    with_messages(s);
    s.change_notify(1, Some(LOUNGE), Change::ForAWhile(Level::Nothing, 60));
    s.change_notify(1, Some(4), Change::Level(Some(Level::All)));
    s.open_server_settings(ServerTab::Notifications);
}
