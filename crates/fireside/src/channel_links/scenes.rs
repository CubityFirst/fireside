//! Headless scenes of links to channels, with made-up people and channels.

use fireside_core::{Event, ServerEvent};
use fireside_proto::{Channel, ChannelId, ChannelKind, ServerMsg, TextMessage, channel_link};
use rune::{TextEdit, Tx};

use crate::state::State;

const GENERAL: ChannelId = 1;
const LOUNGE: ChannelId = 3;
/// The longest names there can be: one of words, and one that can't be broken.
const LONG: ChannelId = 20;
const WIDE: ChannelId = 21;

/// The demo server with some more channels, and `lines` in #general.
fn chat(s: &mut State, lines: &[(&str, &str)]) {
    crate::demo(s);
    s.servers[0].protocol = fireside_proto::PROTOCOL_VERSION;
    let mut channels = s.servers[0].channels.clone();
    let more = |id, name: &str, kind| Channel { id, name: name.into(), kind, position: 9, ..channels[2].clone() };
    let more = [
        more(LONG, "plans for the winter gathering 2", ChannelKind::Text),
        more(WIDE, "WWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWW", ChannelKind::Voice),
        more(22, "general-help", ChannelKind::Text),
    ];
    channels.extend(more);
    s.apply(Event::Server { server: 1, event: ServerEvent::Message(ServerMsg::ChannelsUpdated(channels)) });
    s.select_text_channel(GENERAL);
    let now = crate::state::unix_now();
    let message = |(i, (who, body)): (usize, &(&str, &str))| TextMessage {
        channel: GENERAL,
        ..crate::chat_message(1_100 + i as i64, who, now - 3000 + i as i64 * 400, body, None)
    };
    let mut messages: Vec<TextMessage> = lines.iter().enumerate().map(message).collect();
    if let Some(last) = messages.last().map(|m| m.id) {
        let reply = crate::answering(&messages, 1_100);
        messages.push(crate::chat_message(last + 1, "Wren", now - 60, "that's the one", reply));
    }
    s.servers[0].messages.insert(GENERAL, messages);
    s.draft = TextEdit::new("");
}

/// Links of each kind, in and beside other formatting, and in a reply.
pub fn messages(s: &mut State) {
    let long = format!(
        "Everything is in {} and we talk in {} from nine.",
        channel_link::token(LONG),
        channel_link::token(WIDE)
    );
    let lines = [
        ("Juniper", "Screenshots go in #!2, and we meet in #!3 at nine. #!99 is where it was."),
        ("kestrel", long.as_str()),
        ("Moss", "**Read #!6 first**, then ~~#!7~~ (#!4)! ||#!5|| `#!2` #1 #hashtag #ff8800"),
        ("Juniper", "> see #!2\nyes, @ember, that one"),
    ];
    chat(s, &lines);
    let id = s.servers[0].bookmark.id;
    s.draft = crate::channel_links::of(s, id).field("ask in #!22 or #!21, not #!99");
}

/// The list as `#` is typed.
pub fn list(s: &mut State) {
    chat(s, &[("Juniper", "Where should these go?")]);
    s.draft = TextEdit::new("try #");
    s.draft.focused = true;
}

/// The list with some of a name typed.
pub fn filtered(s: &mut State) {
    list(s);
    s.draft = TextEdit::new("try #gen");
    s.draft.focused = true;
}

/// A message with links being edited.
pub fn editing(s: &mut State) {
    chat(s, &[("ember", "Screenshots go in #!2, and we meet in #!3. #!99 is gone.")]);
    s.start_editing(GENERAL, 1_100, &mut Tx::default());
}

/// A voice channel's chat beside its call, where there's little room.
pub fn beside_call(s: &mut State) {
    crate::voice_chat::scenes::beside_call(s);
    let list = s.servers[0].messages.get_mut(&LOUNGE).expect("just filled");
    list[3].body = "It's all in #!2, and then we go to #!4. Not #!99.".into();
}
