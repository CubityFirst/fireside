use fireside_core::{Event, ServerEvent};
use fireside_proto::reads::ChannelRead;
use fireside_proto::{ClientMsg, EVERYONE_ROLE, Overwrite, Permissions, ServerMsg};
use rune::{Env, Runtime, Tx};

use super::*;
use crate::reads::tests::{ME, apply, come_back, connected, reconnect_on, signed_in, text};

const GENERAL: ChannelId = 1;
const SCREENSHOTS: ChannelId = 2;
const LOUNGE: ChannelId = 3;
const PARTY: ChannelId = 4;

fn nothing_unread(channel: ChannelId) -> ChannelRead {
    ChannelRead { channel, latest: 0, read: 0, first_unread: None, unread: 0, mentions: 0 }
}

/// In Lounge's call with it on screen, #general open behind it, everything read.
fn in_call() -> (State, impl FnMut() -> Vec<ClientMsg>) {
    let (mut s, mut sent) = connected();
    apply(&mut s, ServerMsg::ReadState(vec![nothing_unread(LOUNGE), nothing_unread(PARTY)]));
    apply(&mut s, ServerMsg::History { channel: LOUNGE, messages: Vec::new() });
    apply(&mut s, ServerMsg::History { channel: PARTY, messages: Vec::new() });
    s.open_call();
    assert!(s.call_visible() && !s.call_chat_open());
    assert_eq!(open(&s), Some(GENERAL));
    sent();
    (s, sent)
}

fn open(s: &State) -> Option<ChannelId> {
    s.servers[0].text_channel
}

fn typed(s: &mut State, body: &str) {
    s.draft = TextEdit::new(body);
}

/// You're moved to `channel`'s call, or out of voice.
fn moved(s: &mut State, channel: Option<ChannelId>) {
    let mut me = s.servers[0].users.iter().find(|u| u.session == 1).expect("you").clone();
    me.voice_channel = channel;
    apply(s, ServerMsg::UserUpdated(me));
}

fn without(s: &mut State, channel: ChannelId) {
    let mut channels = s.servers[0].channels.clone();
    channels.retain(|c| c.id != channel);
    apply(s, ServerMsg::ChannelsUpdated(channels));
}

fn sent_to(sent: Vec<ClientMsg>) -> Vec<(ChannelId, String)> {
    let texts = sent.into_iter().filter_map(|m| match m {
        ClientMsg::SendText { channel, body, .. } => Some((channel, body)),
        _ => None,
    });
    texts.collect()
}

#[test]
fn closing_and_opening_the_chat_keeps_its_draft_out_of_other_channels() {
    let (mut s, mut sent) = in_call();
    typed(&mut s, "for general");
    s.toggle_call_chat();
    assert!(s.call_chat_open());
    assert_eq!(s.draft.text, "", "what was meant for #general stays there");
    typed(&mut s, "for the call");
    s.toggle_call_chat();
    assert!(s.call_visible() && !s.call_chat_open());
    assert_eq!((open(&s), s.draft.text.as_str()), (Some(GENERAL), "for general"));

    // Each voice channel's is its own. Text channels share theirs, as before.
    s.select_text_channel(PARTY);
    assert!(!s.call_visible(), "another call's chat isn't beside this one");
    assert_eq!(s.draft.text, "");
    s.select_text_channel(SCREENSHOTS);
    assert_eq!(s.draft.text, "for general");
    s.open_call();
    s.toggle_call_chat();
    assert_eq!(s.draft.text, "for the call");
    s.send_draft();
    assert_eq!(sent_to(sent()), [(LOUNGE, "for the call".to_owned())]);
    // Back where you were, by the header's button.
    s.back_from_call();
    assert!(!s.call_visible());
    assert_eq!((open(&s), s.draft.text.as_str()), (Some(SCREENSHOTS), "for general"));
    s.select_text_channel(LOUNGE);
    assert_eq!(s.draft.text, "", "it was sent");
}

#[test]
fn a_draft_waits_on_its_own_server() {
    let (mut s, _) = in_call();
    s.toggle_call_chat();
    typed(&mut s, "for the call");
    s.select(1);
    assert_eq!(s.draft.text, "");
    s.select(0);
    assert_eq!((open(&s), s.draft.text.as_str()), (Some(LOUNGE), "for the call"));
    s.select(1);
    s.remove_server(1);
    assert!(s.voice_drafts.kept.is_empty(), "it went with its server");
}

#[test]
fn a_draft_for_a_text_channel_taken_away_meanwhile_isnt_sent_elsewhere() {
    let (mut s, _) = in_call();
    typed(&mut s, "only for general");
    s.toggle_call_chat();
    without(&mut s, GENERAL);
    assert!(s.call_chat_open(), "that's not the channel on screen");
    s.toggle_call_chat();
    assert!(open(&s).is_some_and(|id| id != GENERAL));
    assert_eq!(s.draft.text, "");
    assert!(s.servers[0].notice.as_ref().is_some_and(|n| n.contains("was cleared")));
}

#[test]
fn the_chat_follows_the_call_and_outlasts_it() {
    let (mut s, _) = in_call();
    s.toggle_call_chat();
    typed(&mut s, "for lounge");
    // Moved by a moderator, or by pressing another channel.
    moved(&mut s, Some(PARTY));
    assert!(s.call_chat_open());
    assert_eq!((open(&s), s.draft.text.as_str()), (Some(PARTY), ""));
    // The call ends, or you leave it: its chat stays open, in its place.
    typed(&mut s, "for the party");
    moved(&mut s, None);
    assert!(!s.call_visible());
    assert_eq!((open(&s), s.draft.text.as_str()), (Some(PARTY), "for the party"));

    // Another channel's chat stays when you're moved.
    let (mut s, _) = in_call();
    s.toggle_call_chat();
    s.select_text_channel(PARTY);
    moved(&mut s, Some(5));
    assert_eq!(open(&s), Some(PARTY));
}

#[test]
fn losing_the_channel_leads_back_to_the_text_channel_from_before() {
    let (mut s, _) = in_call();
    s.select_text_channel(SCREENSHOTS);
    s.open_call();
    s.toggle_call_chat();
    typed(&mut s, "secret");
    // Deleted, or View channel denied: the server moves you out and stops listing it.
    moved(&mut s, None);
    without(&mut s, LOUNGE);
    assert_eq!((open(&s), s.draft.text.as_str()), (Some(SCREENSHOTS), ""));
    let notice = s.servers[0].notice.clone().unwrap_or_default();
    assert!(notice.starts_with("Lounge was removed, or you can no longer see it."), "{notice}");
    assert!(notice.contains("cleared"), "{notice}");
    assert!(!s.servers[0].messages.contains_key(&LOUNGE));
    s.select_text_channel(PARTY);
    s.select_text_channel(GENERAL);
    assert_eq!(s.draft.text, "", "gone for good");
}

#[test]
fn news_counts_until_its_in_sight() {
    let (mut s, mut sent) = in_call();
    let marked = |sent: Vec<ClientMsg>| {
        sent.iter().any(|m| matches!(m, ClientMsg::MarkRead { channels } if channels.iter().any(|c| c.0 == LOUNGE)))
    };
    let unread = |s: &State| s.servers[0].reads.unread(LOUNGE);
    apply(&mut s, ServerMsg::Text(text(LOUNGE, 201, "Wren")));
    assert_eq!(unread(&s), 1, "the call is on screen, its chat isn't");
    s.toggle_call_chat();
    assert_eq!(unread(&s), 0);
    assert!(marked(sent()));
    apply(&mut s, ServerMsg::Text(text(LOUNGE, 202, "Wren")));
    assert_eq!(unread(&s), 0, "read as it comes");
    sent();

    // Search has its place. (`sync_feeds` runs after every update.)
    s.sync_feeds();
    s.toggle_search(&mut Tx::default());
    s.sync_feeds();
    apply(&mut s, ServerMsg::Text(text(LOUNGE, 203, "Wren")));
    assert_eq!(unread(&s), 1);
    s.close_search();
    s.sync_feeds();
    assert_eq!(unread(&s), 0);
    s.toggle_call_chat();
    apply(&mut s, ServerMsg::Text(text(LOUNGE, 204, "Wren")));
    assert_eq!(unread(&s), 1, "closed");
    // Without joining, too.
    s.select_text_channel(PARTY);
    s.select_text_channel(LOUNGE);
    assert_eq!(unread(&s), 0);

    // A stream over the whole window hides the chat beside the call.
    scenes::watching(&mut s);
    apply(&mut s, ServerMsg::ReadState(vec![nothing_unread(LOUNGE)]));
    s.sync_feeds();
    assert!(s.chat_visible());
    s.video.theater = true;
    s.sync_feeds();
    apply(&mut s, ServerMsg::Text(text(LOUNGE, 2_001, "Wren")));
    assert_eq!(unread(&s), 1);
    s.video.theater = false;
    s.sync_feeds();
    assert_eq!(unread(&s), 0);
}

#[test]
fn links_and_mentions_open_it_beside_the_call() {
    let (mut s, _) = in_call();
    apply(&mut s, ServerMsg::Text(text(LOUNGE, 201, "Wren")));
    s.toggle_call_chat();
    assert!(s.find_key(&mut Tx::default()), "Ctrl+F");
    assert!(s.search_open());
    s.open_message(0, LOUNGE, 201, &mut Tx::default());
    assert!(s.call_chat_open() && !s.search_open());
    // One in another channel takes the call's place, as it always did.
    s.open_message(0, GENERAL, 95, &mut Tx::default());
    assert!(!s.call_visible());
    assert_eq!(open(&s), Some(GENERAL));
}

/// The server from before voice chats: nothing here offers one.
#[test]
fn an_older_server_has_no_voice_chats() {
    let (mut s, mut sent) = in_call();
    s.servers[0].protocol = VOICE_CHAT_SINCE - 1;
    let channel = |s: &State, id| s.servers[0].channel(id).expect("demo channel").clone();
    assert!(!s.servers[0].has_chat(&channel(&s, LOUNGE)) && s.servers[0].has_chat(&channel(&s, GENERAL)));
    let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 780.0), Env::new(true, 1.0));
    rt.frame(0.0);
    assert!(rt.find("channel-3").is_some() && rt.find("call/back").is_some());
    for key in ["channel-3/chat", "channel-4/chat", "call/chat"] {
        assert!(rt.find(key).is_none(), "{key}");
    }
    let mut s = rt.state;
    s.open_channel_dialog(crate::channel_admin::DialogKind::ChannelPermissions(LOUNGE));
    let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 1400.0), Env::new(true, 1.0));
    rt.frame(0.0);
    let shown =
        |rt: &Runtime<State>, p: Permissions| rt.find(&format!("perms/perm-{}", p.0.trailing_zeros())).is_some();
    assert!(shown(&rt, Permissions::VIEW_CHANNELS) && shown(&rt, Permissions::SPEAK));
    assert!(!shown(&rt, Permissions::SEND_MESSAGES) && !shown(&rt, Permissions::BYPASS_SLOW_MODE));
    // Reconnecting to it with a voice channel's chat open from before.
    let mut s = rt.state;
    s.servers[0].text_channel = Some(LOUNGE);
    let channels = s.servers[0].channels.clone();
    apply(&mut s, ServerMsg::ChannelsUpdated(channels));
    assert!(open(&s).is_some_and(|id| !s.servers[0].is_voice(id)));
    assert!(
        !sent()
            .iter()
            .any(|m| matches!(m, ClientMsg::FetchHistory { channel, .. } if *channel >= LOUNGE && *channel <= 5))
    );
}

#[test]
fn the_permissions_dialog_explains_every_row_and_fits() {
    for kind in [GENERAL, LOUNGE] {
        let (mut s, _) = in_call();
        s.open_channel_dialog(crate::channel_admin::DialogKind::ChannelPermissions(kind));
        let mut rt = Runtime::new(s, crate::ui::view, (940.0, 560.0), Env::new(true, 1.0));
        rt.frame(0.0);
        for name in ["Send messages", "Attach files", "Add new reactions", "Bypass slow mode"] {
            assert!(!rt.find_all_by_role("text", name).is_empty(), "{name} in {kind}");
        }
        let ([_, y, _, h], _) = rt.presented("channel-dialog").expect("the dialog");
        assert!(y >= 0.0 && y + h <= 560.0, "{y} {h}");
    }
}

/// `channel` overwritten to deny `deny` to everyone.
fn deny(s: &mut State, channel: ChannelId, deny: Permissions) {
    let mut channels = s.servers[0].channels.clone();
    let c = channels.iter_mut().find(|c| c.id == channel).expect("demo channel");
    c.overwrites = vec![Overwrite { role: EVERYONE_ROLE, allow: Permissions::NONE, deny }];
    apply(s, ServerMsg::ChannelsUpdated(channels));
}

/// Muted, server-muted, deafened or out of the call: only Send messages decides.
#[test]
fn only_send_messages_decides_who_writes() {
    let (mut s, mut sent) = in_call();
    crate::set_roles(&mut s, crate::demo_roles(), &[crate::MEMBER]);
    s.toggle_call_chat();
    let mut me = s.servers[0].users.iter().find(|u| u.session == 1).expect("you").clone();
    me.voice.server_mute = true;
    me.voice.self_mute = true;
    me.voice.self_deaf = true;
    apply(&mut s, ServerMsg::UserUpdated(me));
    typed(&mut s, "typing instead");
    s.send_draft();
    moved(&mut s, None);
    typed(&mut s, "from outside");
    s.send_draft();
    deny(&mut s, LOUNGE, Permissions::CONNECT_VOICE);
    typed(&mut s, "can't join");
    s.send_draft();
    let expected = ["typing instead", "from outside", "can't join"].map(|b| (LOUNGE, b.to_owned()));
    assert_eq!(sent_to(sent()), expected);
    deny(&mut s, LOUNGE, Permissions::SEND_MESSAGES);
    assert!(!s.servers[0].can_in(LOUNGE, Permissions::SEND_MESSAGES));
    let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 780.0), Env::new(true, 1.0));
    rt.frame(0.0);
    let boxes = rt.find_all_by_role("textbox", "Message");
    assert!(!boxes.is_empty() && boxes.iter().all(|b| b.disabled), "the message box is off");
}

type Scene = fn(&mut State);

/// The chat takes room from the people and streams, never from what controls the call.
#[test]
fn the_chat_never_covers_the_calls_controls() {
    let scenes: [(&str, Scene); 7] = [
        ("cameras", scenes::beside_call),
        ("a screen share", scenes::watching),
        ("a screen share with sound", scenes::watching_sound),
        ("a screen share and cameras", scenes::watching_cameras),
        ("long names", scenes::long_names),
        ("search", scenes::search),
        ("gifs", scenes::gifs),
    ];
    for (what, scene) in scenes {
        for size in [(1240.0, 780.0), (940.0, 560.0), (1240.0, 560.0), (1600.0, 600.0)] {
            let mut s = crate::offline_state();
            scene(&mut s);
            let mut rt = Runtime::new(s, crate::ui::view, size, Env::new(true, 1.0));
            rt.frame(0.0);
            let rect = |key: &str| rt.presented(key).map(|(r, _)| r);
            let pane = rect("chat").or(rect("search")).unwrap_or_else(|| panic!("{what} at {size:?}: no chat"));
            assert!(pane[0] + pane[2] <= size.0 + 0.5, "{what} at {size:?}: {pane:?}");
            let mut controls = vec!["call/camera", "call/share-screen", "call/chat", "call/back"];
            if what.starts_with("a screen share") {
                controls.extend(["stage/pop-out", "stage/full-screen", "stage/stop"]);
            }
            let mut before = 0.0;
            for key in controls {
                let [x, y, w, h] = rect(key).unwrap_or_else(|| panic!("{what} at {size:?}: no {key}"));
                assert!(w >= 20.0 && x >= 0.0 && x + w <= size.0, "{what} at {size:?}: {key}");
                assert!(y + h <= pane[1] || x + w <= pane[0], "{what} at {size:?}: the chat covers {key}");
                if key.starts_with("stage/pop") {
                    before = 0.0;
                }
                assert!(x >= before, "{what} at {size:?}: {key} is under the one before");
                before = x + w;
                if let Some(picker) = rect("gif-picker") {
                    assert!(picker[1] >= y + h, "{what} at {size:?}: the picker covers {key}");
                }
            }
            if what.ends_with("sound") {
                let [mute, slider, video] = ["stage/mute", "stage/volume", "stage/video"].map(|key| rect(key).unwrap());
                assert!(mute[0] >= 320.0 && mute[0] + mute[2] <= slider[0], "{size:?}: {mute:?}");
                assert!(slider[2] >= 90.0 && slider[0] + slider[2] <= pane[0], "{size:?}: {slider:?}");
                assert!(slider[1] + slider[3] <= video[1] + 0.5, "{size:?}: the picture covers the volume");
                let end = rect("stage/pop-out").unwrap();
                assert!(slider[0] + slider[2] <= end[0] || slider[1] >= end[1] + end[3], "{size:?}: under a button");
            }
            // A wide picture in a short window doesn't push these out of it.
            let below = ["me", "chat/compose", "stage/video", "call/strip"];
            for (key, [_, y, _, h]) in below.iter().filter_map(|k| Some((k, rect(k)?))) {
                assert!(h > 20.0 && y + h <= size.1 + 0.5, "{what} at {size:?}: {key} is cut off");
            }
            if let Some([_, y, _, h]) = rect("call/grid") {
                assert!(h > 100.0 && y + h <= size.1 + 0.5, "{what} at {size:?}");
            }
        }
    }
}

#[test]
fn the_buttons_open_and_close_it() {
    let (s, _) = in_call();
    let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 780.0), Env::new(true, 1.0));
    rt.frame(0.0);
    rt.click("call/chat");
    assert!(rt.state.call_chat_open() && rt.find("call/header").is_some() && rt.find("chat").is_some());
    rt.click("chat/close");
    assert!(!rt.state.call_chat_open() && rt.state.call_visible());
    // From the sidebar, without joining.
    rt.click("channel-4/chat");
    assert!(!rt.state.call_visible());
    assert_eq!(open(&rt.state), Some(PARTY));
    assert_eq!(rt.state.servers[0].my_voice_channel(), Some(LOUNGE), "still in the other call");
    assert!(rt.find("chat/audience").is_some(), "says who reads it");
    rt.click("channel-3/chat");
    assert_eq!(open(&rt.state), Some(LOUNGE));
}

/// Opens Lounge's chat beside its call with everything open over its message box that sends
/// something later: the GIF picker with a result, a time to send at, the emoji picker and "who did
/// you mean" for a message to schedule.
fn popups(s: &mut State) {
    s.toggle_call_chat();
    crate::set_roles(s, crate::demo_roles(), &[crate::MEMBER]);
    typed(s, "@sam later");
    s.who = Some(crate::state::WhoPicker {
        name: "sam".into(),
        options: vec![Target::Person("sam-1".into()), Target::Person("sam-2".into())],
        picked: 0,
        text: s.draft.text.clone(),
        send_at: Some(i64::MAX),
    });
    s.toggle_send_later(&mut Tx::default());
    crate::open_gif_picker(s, "fire", crate::ui::gif_picker::Results::Idle);
    let gifs = crate::demo_gifs(s, &["This Is Fine"]);
    s.gifs.picker.as_mut().expect("just opened").results = crate::shown("fire", gifs, false);
    s.toggle_emoji_picker(&mut Tx::default());
    assert_eq!(opened(s), [true; 4]);
}

fn opened(s: &State) -> [bool; 4] {
    [s.gifs.picker.is_some(), s.schedule.menu.is_some(), s.chat.picker.is_some(), s.who.is_some()]
}

/// What reached a server for a channel, now or later.
fn went_out(sent: Vec<ClientMsg>) -> Vec<ClientMsg> {
    let out = |m: &ClientMsg| matches!(m, ClientMsg::SendText { .. } | ClientMsg::ScheduleText { .. });
    sent.into_iter().filter(out).collect()
}

#[test]
fn what_was_opened_for_one_channel_doesnt_send_in_another() {
    type Change = fn(&mut State);
    let changes: [(&str, Change); 6] = [
        ("moved to another call", |s| moved(s, Some(PARTY))),
        ("another channel", |s| s.select_text_channel(GENERAL)),
        ("another server", |s| s.select(1)),
        ("the chat closed", |s| s.close_call_chat()),
        ("not allowed to write", |s| deny(s, LOUNGE, Permissions::SEND_MESSAGES)),
        ("the channel is gone", |s| {
            moved(s, None);
            without(s, LOUNGE);
        }),
    ];
    for (what, change) in changes {
        let (mut s, _) = in_call();
        popups(&mut s);
        change(&mut s);
        assert_eq!(opened(&s), [false; 4], "{what}");

        // Pressed all the same, on what was still drawn from before.
        let (mut s, mut sent) = in_call();
        popups(&mut s);
        let (gifs, later) = (s.gifs.picker.take(), s.schedule.menu.take());
        change(&mut s);
        (s.gifs.picker, s.schedule.menu) = (gifs, later);
        typed(&mut s, "for here");
        s.send_gif(0, &mut Tx::default());
        s.schedule_draft(crate::schedule::now().timestamp().as_second() + 600, &mut Tx::default());
        assert_eq!(went_out(sent()), [], "{what}");
        assert_eq!(s.draft.text, "for here", "{what}");
    }

    // Nothing changed: they stay through whatever else happens, and go where they were opened.
    let (mut s, mut sent) = in_call();
    popups(&mut s);
    apply(&mut s, ServerMsg::Text(text(GENERAL, 201, "Wren")));
    moved(&mut s, None);
    assert_eq!(opened(&s), [true; 4], "the call ended, and its chat stayed open");
    s.send_gif(0, &mut Tx::default());
    s.schedule_draft(crate::schedule::now().timestamp().as_second() + 600, &mut Tx::default());
    let out = went_out(sent());
    assert!(
        matches!(
            &out[..],
            [ClientMsg::SendText { channel: LOUNGE, .. }, ClientMsg::ScheduleText { channel: LOUNGE, .. }]
        ),
        "{out:?}"
    );
}

/// An edit ends with a move, and so does what a message's menu, opened before, could start.
#[test]
fn a_messages_menu_does_nothing_in_another_channel() {
    let (mut s, mut sent) = in_call();
    s.toggle_call_chat();
    apply(&mut s, ServerMsg::Text(text(LOUNGE, 201, "ember")));
    s.start_editing(LOUNGE, 201, &mut Tx::default());
    assert!(s.is_editing(LOUNGE, 201));
    s.edit.field = TextEdit::new("changed");
    moved(&mut s, Some(PARTY));
    s.save_edit(&mut Tx::default());
    s.start_editing(LOUNGE, 201, &mut Tx::default());
    s.reply_to(LOUNGE, 201, &mut Tx::default());
    s.open_reaction_picker(LOUNGE, 201, "msg-201".into(), &mut Tx::default());
    assert!(s.edit.target.is_none() && s.replies.to.is_none());
    assert!(s.chat.picker.is_none(), "nothing out of sight to take the next Escape");
    assert!(!sent().iter().any(|m| matches!(m, ClientMsg::EditMessage { .. })));

    // Nor for a message that was deleted while its menu was open.
    apply(&mut s, ServerMsg::Text(text(PARTY, 203, "Wren")));
    assert_eq!(open(&s), Some(PARTY));
    s.open_reaction_picker(PARTY, 203, "msg-203".into(), &mut Tx::default());
    assert!(s.chat.picker.take().is_some());
    apply(&mut s, ServerMsg::MessageDeleted { channel: PARTY, message: 203 });
    s.open_reaction_picker(PARTY, 203, "msg-203".into(), &mut Tx::default());
    assert!(s.chat.picker.is_none());
}

fn replying(s: &State) -> Option<(i64, bool)> {
    s.current_reply().map(|r| (r.message, r.ping))
}

#[test]
fn every_chat_keeps_what_it_answers() {
    let (mut s, mut sent) = in_call();
    for (channel, id) in [(LOUNGE, 201), (LOUNGE, 202), (PARTY, 203)] {
        apply(&mut s, ServerMsg::Text(text(channel, id, "Wren")));
    }
    s.reply_to(GENERAL, 95, &mut Tx::default());
    s.toggle_call_chat();
    assert_eq!(replying(&s), None);
    s.reply_to(LOUNGE, 201, &mut Tx::default());
    s.toggle_reply_ping();
    typed(&mut s, "to lounge");
    // Without a word yet, too.
    s.select_text_channel(PARTY);
    s.reply_to(PARTY, 203, &mut Tx::default());
    s.select_text_channel(LOUNGE);
    assert_eq!((replying(&s), s.draft.text.as_str()), (Some((201, false)), "to lounge"));
    s.select_text_channel(PARTY);
    assert_eq!((replying(&s), s.draft.text.as_str()), (Some((203, true)), ""));
    s.select_text_channel(GENERAL);
    assert_eq!(replying(&s), Some((95, true)));
    s.select_text_channel(LOUNGE);
    s.send_draft();
    let answers = sent().into_iter().find_map(|m| match m {
        ClientMsg::SendText { channel, reply_to, pings, .. } => Some((channel, reply_to, pings.len())),
        _ => None,
    });
    assert_eq!(answers, Some((LOUNGE, Some(201), 0)));
    s.select_text_channel(PARTY);
    s.cancel_reply();
    s.select_text_channel(LOUNGE);
    assert_eq!(replying(&s), None, "answered");
    s.select_text_channel(PARTY);
    assert_eq!(replying(&s), None, "called off");
}

#[test]
fn a_reply_to_something_deleted_meanwhile_is_dropped() {
    let (mut s, mut sent) = in_call();
    s.toggle_call_chat();
    for id in [201, 202] {
        apply(&mut s, ServerMsg::Text(text(LOUNGE, id, "Wren")));
    }
    s.reply_to(LOUNGE, 201, &mut Tx::default());
    typed(&mut s, "agreed");
    s.select_text_channel(PARTY);
    // The same id elsewhere is another message.
    apply(&mut s, ServerMsg::MessageDeleted { channel: LOUNGE, message: 202 });
    assert!(s.voice_drafts.replies().any(|r| r.is_some()));
    apply(&mut s, ServerMsg::MessageDeleted { channel: LOUNGE, message: 201 });
    assert!(s.voice_drafts.replies().all(|r| r.is_none()));
    s.select_text_channel(LOUNGE);
    assert_eq!((replying(&s), s.draft.text.as_str()), (None, "agreed"));
    s.send_draft();
    assert!(sent().iter().any(|m| matches!(m, ClientMsg::SendText { reply_to: None, .. })));
}

/// What one identity was writing in voice channels isn't the next one's to send. The text
/// channels' draft stays where it was, as before voice channels had chats.
#[test]
fn switching_identity_clears_what_was_written_in_voice_chats() {
    let write = |s: &mut State, channel, id, body: &str| {
        s.select_text_channel(channel);
        s.reply_to(channel, id, &mut Tx::default());
        typed(s, body);
        s.chosen_pings = vec![(body.to_owned(), Target::Person("sam-1".into()))];
    };
    let start = || {
        let (mut s, _) = in_call();
        for (channel, id) in [(LOUNGE, 201), (PARTY, 203)] {
            apply(&mut s, ServerMsg::Text(text(channel, id, "Wren")));
        }
        write(&mut s, GENERAL, 95, "for general");
        write(&mut s, PARTY, 203, "for the party");
        s
    };
    // The switch, and the server beginning to connect again. Returns what lets the next one in.
    let switch = |s: &mut State| {
        let back = signed_in(s, fireside_proto::PROTOCOL_VERSION);
        s.apply(Event::IdentitySwitched);
        s.apply(Event::Server { server: s.servers[0].bookmark.id, event: ServerEvent::Connecting });
        back
    };
    // With one open.
    let mut s = start();
    write(&mut s, LOUNGE, 201, "for the call");
    s.toggle_send_later(&mut Tx::default());
    let back = switch(&mut s);
    let empty = |s: &State| s.draft.text.is_empty() && s.chosen_pings.is_empty() && s.replies.to.is_none();
    assert!(empty(&s) && s.schedule.menu.is_none());
    come_back(&mut s, back);
    assert!(empty(&s) && open(&s) == Some(LOUNGE));
    s.select_text_channel(PARTY);
    assert!(empty(&s));
    s.select_text_channel(LOUNGE);
    assert!(empty(&s));
    s.select_text_channel(GENERAL);
    assert_eq!((s.draft.text.as_str(), s.chosen_pings.len()), ("for general", 1));

    // With a text channel open.
    let mut s = start();
    s.select_text_channel(GENERAL);
    let back = switch(&mut s);
    assert_eq!((s.draft.text.as_str(), s.chosen_pings.len()), ("for general", 1));
    come_back(&mut s, back);
    assert_eq!((s.draft.text.as_str(), s.chosen_pings.len()), ("for general", 1));
    s.select_text_channel(PARTY);
    assert!(empty(&s));

    // One the server refused, waiting to go back in the message box.
    let mut s = start();
    s.select_text_channel(LOUNGE);
    typed(&mut s, "too soon");
    s.send_draft();
    typed(&mut s, "another");
    let reason = fireside_proto::TextLimit::SlowMode;
    apply(&mut s, ServerMsg::TextTooSoon { channel: LOUNGE, retry_after_ms: 1_000, reason });
    let back = switch(&mut s);
    come_back(&mut s, back);
    s.restore_refused();
    assert!(empty(&s) && open(&s) == Some(LOUNGE), "{}", s.draft.text);

    // The next identity can't see the one that was open. What's meant for text channels stays.
    let mut s = start();
    write(&mut s, LOUNGE, 201, "for the call");
    let mut back = switch(&mut s);
    let ServerEvent::Connected { channels, .. } = &mut back else { unreachable!() };
    channels.retain(|c| c.id != LOUNGE);
    come_back(&mut s, back);
    assert_eq!((open(&s), s.draft.text.as_str()), (Some(GENERAL), "for general"));
}

/// The draft for text channels waits while a voice channel's chat is open, on a server with no text
/// channel to come back to. Nothing about the switch may take that chat for a text channel.
#[test]
fn switching_identity_in_a_voice_chat_keeps_the_draft_for_text_channels() {
    let on = |s: &mut State, server, event| s.apply(Event::Server { server, event });
    let start = || {
        let (mut s, _) = connected();
        let mut other = Server::new(fireside_core::store::Bookmark { id: 2, ..s.servers[0].bookmark.clone() });
        let mut general = s.servers[0].channel(GENERAL).expect("demo channel").clone();
        general.id = 21;
        (other.status, other.channels, other.text_channel) = (Status::Online, vec![general], Some(21));
        s.servers.truncate(1);
        s.servers.push(other);
        let mut channels = s.servers[0].channels.clone();
        channels.retain(|c| c.kind == ChannelKind::Voice);
        apply(&mut s, ServerMsg::ChannelsUpdated(channels));
        s.select_text_channel(LOUNGE);
        assert!(s.servers[0].last_text.is_none());

        s.select(1);
        typed(&mut s, "for server 2");
        s.select(0);
        assert_eq!((open(&s), s.draft.text.as_str()), (Some(LOUNGE), ""));
        s
    };
    for (switches, visible) in [(1, true), (1, false), (2, true), (2, false)] {
        let case = format!("{switches} switches, visible: {visible}");
        let mut s = start();
        let mut back = signed_in(&s, fireside_proto::PROTOCOL_VERSION);
        let mut other_back = back.clone();
        for _ in 0..switches {
            s.apply(Event::IdentitySwitched);
            for server in [1, 2] {
                on(&mut s, server, ServerEvent::Connecting);
            }
            assert_eq!((open(&s), s.draft.text.as_str()), (Some(LOUNGE), ""), "{case}");
        }
        let ServerEvent::Connected { channels, .. } = &mut back else { unreachable!() };
        channels.retain(|c| visible || c.id != LOUNGE);
        on(&mut s, 1, back);
        // Without it no chat is open there, so the box has the text channels' draft again.
        let (chat, draft) = if visible { (Some(LOUNGE), "") } else { (None, "for server 2") };
        assert_eq!((open(&s), s.draft.text.as_str()), (chat, draft), "{case}");
        assert_eq!(s.servers[0].open_voice, None, "it can be looked up now");
        let notice = s.servers[0].notice.clone().unwrap_or_default();
        assert!(!notice.contains("cleared"), "{case}: {notice}");

        let ServerEvent::Connected { channels, .. } = &mut other_back else { unreachable!() };
        channels.truncate(1);
        (channels[0].id, channels[0].kind) = (21, ChannelKind::Text);
        on(&mut s, 2, other_back);
        s.select(1);
        assert_eq!(s.draft.text, "for server 2", "{case}");
        s.select(0);
        assert_eq!(s.draft.text, draft, "{case}");
    }
}

/// The server went back to a version without voice chats, with something unread in one.
#[test]
fn an_older_server_leaves_no_counts_nobody_can_reach() {
    let (mut s, _) = in_call();
    for (channel, id) in [(LOUNGE, 201), (GENERAL, 202)] {
        let mut ping = text(channel, id, "Wren");
        ping.pings = vec![ME.into()];
        s.window_focused = false;
        apply(&mut s, ServerMsg::Text(ping));
    }
    s.servers[0].reads.line = Some(crate::reads::Line { channel: LOUNGE, first: 201, count: 1, hidden: false });
    assert_eq!(s.servers[0].ping_total(), 2);
    reconnect_on(&mut s, VOICE_CHAT_SINCE);
    assert_eq!(s.servers[0].ping_total(), 2, "it still has them");
    reconnect_on(&mut s, VOICE_CHAT_SINCE - 1);
    let reads = &s.servers[0].reads;
    assert_eq!((reads.mentions(LOUNGE), reads.unread(LOUNGE), reads.line.is_none()), (0, 0, true));
    assert_eq!(s.servers[0].ping_total(), 1, "the text channel's");
}

/// Every stream under the one being watched keeps its size and can be reached.
#[test]
fn more_cameras_than_fit_scroll_under_a_screen_share() {
    for (size, fits) in [((1240.0, 780.0), true), ((940.0, 560.0), false), ((1600.0, 600.0), true)] {
        let mut s = crate::offline_state();
        scenes::watching_cameras(&mut s);
        let mut rt = Runtime::new(s, crate::ui::view, size, Env::new(true, 1.0));
        rt.frame(0.0);
        let strip = rt.presented("call/strip").expect("the strip").0;
        let chat = rt.presented("chat").expect("the chat").0;
        assert!(strip[0] + strip[2] <= chat[0] + 0.5 && strip[1] + strip[3] <= size.1, "{size:?}: {strip:?}");
        let tiles = ["tile-me-1", "tile-my-share", "tile-2-1", "tile-3-1", "tile-3-2"];
        let inside = |rt: &Runtime<State>, key: &str| {
            let [x, y, w, h] = rt.presented(key).unwrap_or_else(|| panic!("{size:?}: no {key}")).0;
            assert!(w >= 96.0 && (h - w * 9.0 / 16.0).abs() < 1.0, "{size:?}: {key} is squashed: {w}x{h}");
            assert!(y >= strip[1] - 0.5 && y + h <= strip[1] + strip[3] + 0.5, "{size:?}: {key} is cut off");
            x >= strip[0] - 0.5 && x + w <= strip[0] + strip[2] + 0.5
        };
        let mut end = strip[0];
        for key in tiles {
            let x = rt.presented(key).expect(key).0[0];
            assert!(x >= end, "{size:?}: {key} is over the one before");
            end = x + rt.presented(key).expect(key).0[2];
        }
        let shown = tiles.iter().filter(|key| inside(&rt, key)).count();
        assert_eq!(shown == tiles.len(), fits, "{size:?}: {shown} in view");
        for key in tiles {
            rt.update(|_, tx| tx.scroll_into_view_in("call/strip", key));
            for _ in 0..90 {
                rt.frame(1.0 / 60.0);
            }
            assert!(inside(&rt, key), "{size:?}: {key} can't be reached");
        }
    }
}

/// Whether anything is typed or answered in the message box or put away, but for text channels.
fn waiting(s: &mut State) -> bool {
    s.voice_drafts.kept.retain(|of, _| of.is_some());
    !s.draft.text.is_empty() || s.replies.to.is_some() || !s.voice_drafts.kept.is_empty()
}

fn cleared(s: &State) -> bool {
    s.servers[0].notice.as_ref().is_some_and(|n| n.contains("was cleared"))
}

/// Deleted, hidden, or without a chat now that the server is an older version: a reply started in
/// the channel on screen goes with it, and stays gone when the channel is back.
#[test]
fn a_reply_doesnt_come_back_with_the_channel_it_was_in() {
    type Change = fn(&mut State, ChannelId);
    let gone: Change = |s, channel| without(s, channel);
    let mut back = Vec::new();
    let older: Change = |s, _| reconnect_on(s, VOICE_CHAT_SINCE - 1);
    for (what, channel, id, lose) in
        [("voice", LOUNGE, 201, gone), ("older server", LOUNGE, 201, older), ("text", GENERAL, 95, gone)]
    {
        let (mut s, _) = in_call();
        apply(&mut s, ServerMsg::Text(text(LOUNGE, 201, "Wren")));
        s.select_text_channel(channel);
        let message = s.servers[0].message(channel, id).expect("loaded").clone();
        s.reply_to(channel, id, &mut Tx::default());
        assert_eq!(replying(&s), Some((id, true)), "{what}");
        let channels = s.servers[0].channels.clone();
        lose(&mut s, channel);
        assert_ne!(open(&s), Some(channel), "{what}");
        // Parked with the text channels' draft on the way to a voice chat, if it were still there.
        s.select_text_channel(PARTY);
        reconnect_on(&mut s, VOICE_CHAT_SINCE);
        apply(&mut s, ServerMsg::ChannelsUpdated(channels));
        s.select_text_channel(channel);
        apply(&mut s, ServerMsg::History { channel, messages: vec![message] });
        if replying(&s).is_some() || waiting(&mut s) {
            back.push(what);
        }
    }
    assert_eq!(back, [""; 0]);
}

/// One in a text channel that isn't on screen, with or without a voice chat open.
#[test]
fn a_reply_out_of_sight_goes_with_its_channel() {
    for elsewhere in [SCREENSHOTS, LOUNGE] {
        let (mut s, _) = in_call();
        s.reply_to(GENERAL, 95, &mut Tx::default());
        s.select_text_channel(SCREENSHOTS);
        s.select_text_channel(elsewhere);
        without(&mut s, GENERAL);
        assert!(s.replies.to.is_none() && s.voice_drafts.replies().all(|r| r.is_none()), "{elsewhere}");
    }
}

#[test]
fn drafts_put_away_go_with_their_channel() {
    type Change = fn(&mut State);
    let changes: [(&str, Change); 3] = [
        ("deleted or hidden", |s| without(s, LOUNGE)),
        ("gone while away", |s| {
            s.servers[0].channels.retain(|c| c.id != LOUNGE);
            reconnect_on(s, VOICE_CHAT_SINCE);
        }),
        ("an older server", |s| reconnect_on(s, VOICE_CHAT_SINCE - 1)),
    ];
    for (what, change) in changes {
        for body in ["for the call", ""] {
            let (mut s, _) = in_call();
            apply(&mut s, ServerMsg::Text(text(LOUNGE, 201, "Wren")));
            s.toggle_call_chat();
            s.reply_to(LOUNGE, 201, &mut Tx::default());
            typed(&mut s, body);
            let file = crate::files::Incoming::Bytes { name: "a.txt".into(), bytes: b"hi".to_vec() };
            let spot = crate::attach::Spot::Channel(1, LOUNGE);
            s.attach_files(spot.clone(), vec![file]);
            assert_eq!(s.attach.drafts(&spot).len(), 1);
            s.select_text_channel(GENERAL);
            s.servers[0].notice = None;
            change(&mut s);
            assert!(s.voice_drafts.kept.is_empty() && s.attach.drafts(&spot).is_empty(), "{what}");
            assert_eq!(cleared(&s), !body.is_empty(), "{what}: said only if something typed is gone");
        }
    }

    // The one on screen and one put away at once: both are told of.
    let (mut s, _) = in_call();
    s.toggle_call_chat();
    typed(&mut s, "for the call");
    s.select_text_channel(PARTY);
    typed(&mut s, "for the party");
    let mut channels = s.servers[0].channels.clone();
    channels.retain(|c| c.kind == ChannelKind::Text);
    apply(&mut s, ServerMsg::ChannelsUpdated(channels));
    let notice = s.servers[0].notice.clone().unwrap_or_default();
    assert_eq!(notice.matches("cleared").count(), 2, "{notice}");
    assert!(!waiting(&mut s));

    // Two put away that go one after the other: told once.
    let (mut s, _) = in_call();
    for channel in [LOUNGE, PARTY, GENERAL] {
        s.select_text_channel(channel);
        typed(&mut s, "hello");
    }
    without(&mut s, LOUNGE);
    without(&mut s, PARTY);
    let notice = s.servers[0].notice.clone().unwrap_or_default();
    assert_eq!(notice.matches("cleared").count(), 1, "{notice}");
}

/// A connection that drops and comes back is no reason to lose anything typed.
#[test]
fn a_short_drop_keeps_every_draft_and_reply() {
    let (mut s, _) = in_call();
    let replies = [(GENERAL, 95), (PARTY, 203), (LOUNGE, 201)];
    for (channel, id) in &replies[1..] {
        apply(&mut s, ServerMsg::Text(text(*channel, *id, "Wren")));
    }
    for (channel, id) in replies {
        s.select_text_channel(channel);
        s.reply_to(channel, id, &mut Tx::default());
        typed(&mut s, &format!("for {channel}"));
    }
    reconnect_on(&mut s, VOICE_CHAT_SINCE);
    assert!(!cleared(&s));
    for (channel, id) in replies {
        s.select_text_channel(channel);
        apply(&mut s, ServerMsg::History { channel, messages: vec![text(channel, id, "Wren")] });
        assert_eq!((replying(&s), s.draft.text.clone()), (Some((id, true)), format!("for {channel}")));
    }
}
