use fireside_proto::{ClientMsg, MessageId, ScheduledText, ServerMsg, TextMessage};
use rune::{Key, KeyEvent, Tx};

use super::*;
use crate::reads::tests::{ME, apply, connected, text};
use crate::ui::markdown::{self, Block};

const GENERAL: ChannelId = 1;
const SCREENSHOTS: ChannelId = 2;
const LOUNGE: ChannelId = 3;

fn change(s: &mut State, change: impl FnOnce(&mut Vec<Channel>)) {
    let mut channels = s.servers[0].channels.clone();
    change(&mut channels);
    apply(s, ServerMsg::ChannelsUpdated(channels));
}

fn rename(s: &mut State, id: ChannelId, name: &str) {
    change(s, |list| list.iter_mut().find(|c| c.id == id).unwrap().name = name.into());
}

fn hide(s: &mut State, id: ChannelId) {
    change(s, |list| list.retain(|c| c.id != id));
}

fn typing(s: &mut State, body: &str) {
    s.draft = TextEdit::new(body);
    s.draft.focused = true;
}

/// What the list offers, by name.
fn offered(s: &State) -> Vec<String> {
    s.suggestions().map(|l| l.items.iter().map(|i| i.word().to_owned()).collect()).unwrap_or_default()
}

/// Presses Enter in the message box as it's typed there.
fn pick(s: &mut State) {
    let enter = KeyEvent { key: Key::Enter, mods: Default::default() };
    assert!(s.mention_key(&enter, &mut Tx::default()));
}

fn sent_bodies(sent: Vec<ClientMsg>) -> Vec<String> {
    let bodies = sent.into_iter().filter_map(|m| match m {
        ClientMsg::SendText { body, .. }
        | ClientMsg::EditMessage { body, .. }
        | ClientMsg::ScheduleText { body, .. } => Some(body),
        _ => None,
    });
    bodies.collect()
}

fn mine(id: MessageId, body: &str) -> TextMessage {
    TextMessage { author_uid: ME.into(), body: body.into(), ..text(GENERAL, id, "ember") }
}

#[test]
fn the_list_offers_channels_and_a_pick_is_sent_by_id() {
    let (mut s, mut sent) = connected();
    typing(&mut s, "try #");
    let all = offered(&s);
    assert_eq!(all.len(), s.servers[0].channels.len(), "{all:?}");
    assert!(all.contains(&"Lounge".to_owned()) && all.contains(&"general".to_owned()), "voice ones too: {all:?}");
    typing(&mut s, "try #LOU");
    assert_eq!(offered(&s), ["Lounge"]);
    typing(&mut s, "#!2");
    assert_eq!(offered(&s), ["screenshots"]);
    for none in ["#nope", "a#lou", "##lou", "https://example.com/#lou", "# Lounge", "#1"] {
        typing(&mut s, none);
        assert_eq!(offered(&s), Vec::<String>::new(), "{none}");
    }

    typing(&mut s, "try #lou");
    pick(&mut s);
    assert_eq!(s.draft.text, "try #Lounge ");
    assert_eq!(offered(&s), Vec::<String>::new(), "it's a link now, not a name being typed");
    // The name isn't what's sent, so it can change under it.
    rename(&mut s, LOUNGE, "Den");
    s.send_draft();
    assert_eq!(sent_bodies(sent()), ["try #!3"]);
}

#[test]
fn the_nearer_of_the_two_lists_shows() {
    let (mut s, _sent) = connected();
    typing(&mut s, "#lou @jun");
    assert_eq!(offered(&s), ["Juniper"]);
    typing(&mut s, "@Juniper #lou");
    assert_eq!(offered(&s), ["Lounge"]);
    // An `@` in a channel's name, with nobody to go with it.
    rename(&mut s, LOUNGE, "den @home");
    typing(&mut s, "#den @ho");
    assert_eq!(offered(&s), ["den @home"]);
}

#[test]
fn a_typed_name_links_only_if_it_is_a_channel_you_see() {
    let (mut s, mut sent) = connected();
    hide(&mut s, 5);
    sent();
    for (typed, expect) in [
        ("see #General and #listening party.", "see #!1 and #!4."),
        ("#AFK #hashtag #1 #ff8800 `#general`", "#AFK #hashtag #1 #ff8800 `#general`"),
        ("#!2 #!5", "#!2 #!5"),
    ] {
        typing(&mut s, typed);
        s.send_draft();
        assert_eq!(sent_bodies(sent()), [expect]);
    }
    // A server from before links gets what was typed, and what's in its messages is only text.
    s.servers[0].protocol = SINCE - 1;
    typing(&mut s, "see #general #");
    assert_eq!(offered(&s), Vec::<String>::new());
    s.send_draft();
    assert_eq!(sent_bodies(sent()), ["see #general #"]);
    assert_eq!(s.servers[0].links().readable("#!2"), "#!2");
}

#[test]
fn length_and_pings_go_by_what_is_sent() {
    let (mut s, mut sent) = connected();
    rename(&mut s, LOUNGE, "for @everyone and @Juniper too");
    sent();
    typing(&mut s, "in #for @everyone and @Juniper too");
    s.send_draft();
    let said = sent().into_iter().find_map(|m| match m {
        ClientMsg::SendText { body, pings, .. } => Some((body, pings)),
        _ => None,
    });
    assert_eq!(said, Some(("in #!3".into(), Vec::new())));

    let body = "#for @everyone and @Juniper too ".repeat(200);
    assert!(body.len() > fireside_proto::MAX_TEXT_LEN);
    typing(&mut s, &body);
    s.send_draft();
    assert_eq!(sent_bodies(sent()), ["#!3 ".repeat(200).trim()]);
}

#[test]
fn a_chip_that_cannot_be_a_link_is_its_name() {
    let (s, _sent) = connected();
    let links = s.servers[0].links();
    let after = |before: &str, after: &str| {
        let mut field = TextEdit::new(before);
        field.insert_pill(links.chip(SCREENSHOTS), "#screenshots");
        field.insert(after);
        links.typed(&field)
    };
    assert_eq!(after("see ", ", ok"), "see #!2, ok");
    assert_eq!(after("see ", "2"), "see #screenshots2");
    assert_eq!(after("`", "`"), "`#screenshots`");
    assert_eq!(after("a", ""), "a#screenshots");
}

#[test]
fn a_draft_taken_to_another_server_links_nothing_of_the_first() {
    let (mut s, mut sent) = connected();
    typing(&mut s, "try #lou");
    pick(&mut s);
    typing_on(&mut s, 1);
    // Id 3 is another channel there, and there's none called Lounge.
    s.servers[1].channels[0].name = "secret plans".into();
    s.send_draft();
    assert_eq!(sent_bodies(sent()), ["try #Lounge"]);
}

/// Goes to the server at `index`, made like the first, with only channel 3.
fn typing_on(s: &mut State, index: usize) {
    let channel = s.servers[0].channels.iter().find(|c| c.id == LOUNGE).unwrap().clone();
    let first = &s.servers[0];
    let (users, session, roles, info) = (first.users.clone(), first.session, first.roles.clone(), first.info.clone());
    let server = &mut s.servers[index];
    (server.users, server.session, server.roles, server.info) = (users, session, roles, info);
    server.protocol = SINCE;
    server.status = Status::Online;
    server.channels = vec![Channel { kind: fireside_proto::ChannelKind::Text, ..channel }];
    server.text_channel = Some(LOUNGE);
    s.select(index);
}

#[test]
fn editing_shows_names_and_keeps_ids() {
    let (mut s, mut sent) = connected();
    let tx = &mut Tx::default();
    apply(&mut s, ServerMsg::Text(mine(200, "#!2, #!3 or #!99")));
    sent();
    s.start_editing(GENERAL, 200, tx);
    assert_eq!(s.edit.field.text, "#screenshots, #Lounge or unknown channel");
    // Renamed meanwhile, and saved as it was: no edit.
    rename(&mut s, LOUNGE, "Den");
    sent();
    s.save_edit(tx);
    assert_eq!((s.edit.target, sent_bodies(sent())), (None, Vec::new()));

    s.start_editing(GENERAL, 200, tx);
    let end = s.edit.field.text.len();
    s.edit.field.set_caret(end);
    s.edit.field.insert(", see #general");
    s.save_edit(tx);
    assert_eq!(sent_bodies(sent()), ["#!2, #!3 or #!99, see #!1"]);
}

#[test]
fn text_that_comes_back_to_the_message_box_keeps_its_links() {
    let (mut s, mut sent) = connected();
    let scheduled = ScheduledText {
        id: 7,
        channel: GENERAL,
        body: "at #!3".into(),
        pings: Vec::new(),
        role_pings: Vec::new(),
        send_at: 1,
        failed: None,
    };
    apply(&mut s, ServerMsg::ScheduledTexts(vec![scheduled]));
    s.edit_scheduled(7, &mut Tx::default());
    assert_eq!(s.draft.text, "at #Lounge");
    s.send_draft();
    assert_eq!(sent_bodies(sent()), ["at #!3"]);

    // Refused by slow mode.
    apply(
        &mut s,
        ServerMsg::TextTooSoon { channel: GENERAL, retry_after_ms: 1, reason: fireside_proto::TextLimit::Flood },
    );
    assert_eq!((s.draft.text.as_str(), s.draft.pills().count()), ("at #Lounge", 1));
}

#[test]
fn names_follow_the_channel_list() {
    let (mut s, _sent) = connected();
    let label = |s: &State, id| s.servers[0].links().label(id);
    assert_eq!((label(&s, LOUNGE), label(&s, 99)), ("#Lounge".into(), UNKNOWN.into()));
    let query = Default::default();
    let found = crate::search::Found::new(text(GENERAL, 1, "Wren"), &query, s.servers[0].links());
    let found = |body: &str| {
        let mut f = found.clone();
        f.message.body = body.into();
        f
    };
    s.mentions.open = Some(s.servers[0].bookmark.id);
    s.search.open = Some(s.servers[0].bookmark.id);
    s.mentions.list = Some(vec![found("ask in #!3")]);
    s.search.results =
        Some(crate::search::Results { query: query.clone(), found: vec![found("**#!3** `#!3` ||#!3||")], next: None });
    let excerpts = |s: &State| {
        let results = s.search.results.as_ref().unwrap();
        (s.mentions.list.as_ref().unwrap()[0].excerpt.text.clone(), results.found[0].excerpt.text.clone())
    };
    rename(&mut s, LOUNGE, "Den");
    assert_eq!(label(&s, LOUNGE), "#Den");
    assert_eq!(excerpts(&s), ("ask in #Den".into(), "#Den #!3 [spoiler]".into()));
    // Hidden from you reads just as one that never was.
    hide(&mut s, LOUNGE);
    assert_eq!(label(&s, LOUNGE), label(&s, 99));
    assert_eq!(excerpts(&s).0, "ask in unknown channel");
    assert_eq!(s.servers[0].links().readable("#!3 #!99 `#!3`"), "unknown channel unknown channel `#!3`");
}

#[test]
fn a_press_opens_the_chat_and_never_joins() {
    let (mut s, mut sent) = connected();
    let id = s.servers[0].bookmark.id;
    s.open_channel_link(id, SCREENSHOTS);
    assert_eq!(s.servers[0].text_channel, Some(SCREENSHOTS));
    // One you aren't in the call of.
    s.open_channel_link(id, 4);
    assert_eq!(s.servers[0].text_channel, Some(4));
    for nowhere in [(id, 99), (id + 1, SCREENSHOTS)] {
        s.open_channel_link(nowhere.0, nowhere.1);
        assert_eq!(s.servers[0].text_channel, Some(4));
    }
    // Offline they still read as links, but there'd be no way back from another channel.
    let lost = fireside_core::ServerEvent::Disconnected { reason: "lost".into() };
    s.apply(fireside_core::Event::Server { server: id, event: lost });
    assert_eq!(s.servers[0].links().readable("#!2"), "#screenshots");
    s.open_channel_link(id, SCREENSHOTS);
    assert_eq!(s.servers[0].text_channel, Some(4));
    let sent = sent();
    assert!(!sent.iter().any(|m| matches!(m, ClientMsg::JoinVoice { .. } | ClientMsg::LeaveVoice)), "{sent:?}");
}

#[test]
fn messages_have_links_only_where_they_are_written_as_one() {
    let links = |body: &str| {
        let runs = markdown::parse(body).into_iter().flat_map(|b| match b {
            Block::Text(runs) | Block::Quote(runs) => runs,
            Block::Code(_) => Vec::new(),
        });
        runs.filter_map(|r| target(r.link.as_deref()?)).collect::<Vec<_>>()
    };
    assert_eq!(links("#!1, **#!2** (#!3) ||#!4||\n> #!5"), [1, 2, 3, 4, 5]);
    for body in [r"\#!1", "`#!1`", "```\n#!1\n```", "a#!1", "#!1a", "#!01", "https://example.com/#!1", "#general", "#1"]
    {
        assert_eq!(links(body), Vec::<ChannelId>::new(), "{body}");
    }
}

#[test]
fn the_command_list_and_the_channel_list_take_turns() {
    use fireside_proto::integration::{AppCommand, Available};

    let (mut s, mut sent) = connected();
    let command = |name: &str| AppCommand {
        app: 1,
        app_name: "Dice".into(),
        channels: vec![GENERAL],
        name: name.into(),
        description: "Does it".into(),
    };
    let commands = vec![command("deploy"), command("general")];
    apply(&mut s, ServerMsg::Available(Available { commands, ..Default::default() }));
    for (draft, slash, hash) in [
        ("/", true, false),
        ("/gen", true, false),
        ("#", false, true),
        ("/#gen", false, true),
        ("/gen#gen", false, false),
        ("/deploy", true, false),
        ("/deploy #gen", false, true),
        ("#gen /dep", false, false),
    ] {
        typing(&mut s, draft);
        assert_eq!((s.command_list().is_some(), s.suggestions().is_some()), (slash, hash), "{draft}");
    }

    // Tab and Enter pick from the one that shows.
    for key in [Key::Tab, Key::Enter] {
        typing(&mut s, "/dep");
        assert!(press(&mut s, &key));
        assert_eq!(s.draft.text, "/deploy ");
        s.draft.insert("#scre");
        assert!(press(&mut s, &key));
        assert!(s.draft.text.starts_with("/deploy #screenshots"), "{}", s.draft.text);
    }
    // Escape closes only that one, and Enter then runs the command, with what was typed.
    typing(&mut s, "/deploy #scre");
    assert!(press(&mut s, &Key::Escape) && s.suggestions().is_none());
    assert!(!press(&mut s, &Key::Enter));
    typing(&mut s, "/dep");
    assert!(s.command_list().is_some());
    typing(&mut s, "/deploy #screenshots #!3 #nope");
    s.mention_dismissed = Some(s.draft.text.rfind('#').unwrap());
    sent();
    s.send_draft();
    let ran = sent().into_iter().find_map(|m| match m {
        ClientMsg::RunCommand { arguments, .. } => Some(arguments),
        _ => None,
    });
    assert_eq!(ran.as_deref(), Some("#screenshots #!3 #nope"));
}

/// Presses `key` in the message box: true if a list, or a name or emoji being typed, took it.
fn press(s: &mut State, key: &Key) -> bool {
    let (event, tx) = (KeyEvent { key: key.clone(), mods: Default::default() }, &mut Tx::default());
    s.composer_key(&event, tx) || s.command_key(&event, tx) || s.mention_key(&event, tx)
}

#[test]
fn nothing_completes_a_name_inside_a_chip() {
    let (mut s, mut sent) = connected();
    rename(&mut s, LOUNGE, "for @Juniper");
    for key in [Key::Enter, Key::Tab] {
        typing(&mut s, "in #for");
        assert!(press(&mut s, &key), "picks the channel");
        let (picked, chip) = (s.draft.text.clone(), "in #for @Juniper".len());
        assert_eq!(picked.trim_end(), "in #for @Juniper");
        // After the space that follows it, and right after the chip itself.
        for caret in [picked.len(), chip] {
            s.draft.set_caret(caret);
            assert!(s.suggestions().is_none(), "{caret}");
            press(&mut s, &key);
            assert_eq!((s.draft.text.as_str(), s.draft.pills().count()), (picked.as_str(), 1), "{key:?} at {caret}");
        }
        sent();
        s.send_draft();
        let said = sent().into_iter().find_map(|m| match m {
            ClientMsg::SendText { body, pings, .. } => Some((body, pings)),
            _ => None,
        });
        assert_eq!(said, Some(("in #!3".into(), Vec::new())));
    }
}

/// Nor an emoji's, from the list or by its closing colon.
#[test]
fn no_emoji_replaces_part_of_a_chip() {
    let (mut s, _) = connected();
    for (name, key) in [("at :fir", Key::Enter), ("at :fir", Key::Tab), ("at :fire", Key::Text(":".into()))] {
        rename(&mut s, LOUNGE, name);
        s.draft = s.servers[0].links().field("#!3");
        s.draft.focused = true;
        s.draft.set_caret(s.draft.text.len());
        assert!(!press(&mut s, &key) || key == Key::Tab, "{name}");
        assert_eq!((s.draft.text.clone(), s.draft.pills().count()), (format!("#{name}"), 1));
    }
    // Typed beside a chip, both still work.
    s.draft = s.servers[0].links().field("#!3 @Jun");
    s.draft.focused = true;
    s.draft.set_caret(s.draft.text.len());
    assert!(press(&mut s, &Key::Tab) && s.draft.text.ends_with(" @Juniper "), "{}", s.draft.text);
    s.draft.insert(":fir");
    assert!(press(&mut s, &Key::Tab) && !s.draft.text.ends_with(":fir"), "{}", s.draft.text);
}
